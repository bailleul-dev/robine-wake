//! Device state: alarms, wake sessions, remote buttons and the scheduler.
//!
//! Ports `RobineWake.Settings`, `Scheduler`, `WakeSession`, `Nap` and
//! `RemoteButton`, keeping their rules (revisions, catch-up window, one-shot
//! alarms, smartphone dismiss gate, counter anti-replay).

use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use chrono::{DateTime, Duration, Timelike, Utc};
use robine_core::session::{AudioPhase, CATCH_UP_SECONDS, MAX_SESSION_MS};
use robine_core::{
    Alarm, DismissSource, Errors, SessionConfig, SessionError, SessionEvent, WakeSession,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::command::CommandCache;
use crate::dto::{self, iso8601};
use crate::light::LightScene;
use crate::{Context, LightProgram, Outcome, Platform, RemoteButtonTransport, SESSION_CHANGED, STATE_CHANGED};

/// The guide light programs and log events among a session's effects.
fn light_effects(effects: &[robine_core::SessionEffect], out: &mut Outcome) {
    for effect in effects {
        match effect {
            robine_core::SessionEffect::LightDawn { duration_ms } => {
                out.light.push(LightProgram::Dawn { duration_ms: *duration_ms })
            }
            robine_core::SessionEffect::LightOff => out.light.push(LightProgram::Off),
            robine_core::SessionEffect::PublishEvent { event, data } => {
                out.log.push((event.clone(), data.clone()))
            }
            _ => {}
        }
    }
}

const SNAPSHOT_VERSION: u32 = 1;
/// `session_retention_days`: older sessions are purged once a day.
const SESSION_RETENTION_DAYS: i64 = 30;
const PURGE_INTERVAL_MS: u64 = 24 * 60 * 60 * 1_000;
/// `SessionRecovery`: the states of a session that was still running.
const ACTIVE_STATES: &[&str] = &["starting", "ringing", "exit_candidate", "snoozed", "failed_safe"];
/// `SessionRecovery` looks at `Settings.recent_sessions(20)`.
const RECOVERY_WINDOW: usize = 20;
/// `Scheduler`: `Enum.take(errors, 20)`.
const MAX_SCHEDULER_ERRORS: usize = 20;

const MAC_DOMAIN: &str = "rw-remote-v1";
const MAX_COUNTER: u64 = 9_007_199_254_740_991;
const MIN_PAIRING_SECONDS: u64 = 30;
const MAX_PAIRING_SECONDS: u64 = 300;

/// Error of an operation: a code, or field messages (`validation_failed`).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Error {
    Code(&'static str),
    Validation(Errors),
}

impl From<Errors> for Error {
    fn from(errors: Errors) -> Self {
        Error::Validation(errors)
    }
}

pub(crate) type Result<T> = core::result::Result<T, Error>;

fn validation(field: &str, message: &str) -> Error {
    Error::Validation(BTreeMap::from([(field.to_string(), message.to_string())]))
}

/// Who asked to stop the alarm.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DismissOrigin {
    Smartphone,
    RemoteButton,
}

impl DismissOrigin {
    fn source(self) -> DismissSource {
        match self {
            DismissOrigin::Smartphone => DismissSource::Smartphone,
            DismissOrigin::RemoteButton => DismissSource::RemoteButton,
        }
    }
}

/// What the speaker should play right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioOutput<'a> {
    pub sound_id: &'a str,
    /// Gain in percent of the safety ceiling.
    pub gain: i64,
}

/// The persistent snapshot could not be decoded.
#[derive(Debug)]
pub struct SnapshotError;

/// A session of the history, with the keys `WakeSession` persists
/// (`session_record/1`, `persist_state/1`, `complete/2`).
#[derive(Clone, Debug, Serialize, Deserialize)]
struct SessionRecord {
    id: String,
    alarm_id: String,
    scheduled_for: DateTime<Utc>,
    created_at: DateTime<Utc>,
    state: String,
    #[serde(default)]
    test_mode: bool,
    /// Absent from missed occurrences.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    snooze_count: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    terminal_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ended_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    started_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    audio_phase: Option<String>,
    /// Audible time at the last persisted transition, resumed after a restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    audible_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    snooze_until_utc: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    audio_error: Option<String>,
}

impl SessionRecord {
    /// The time the session's age is measured from (`started_at || created_at`).
    fn started(&self) -> DateTime<Utc> {
        self.started_at.unwrap_or(self.created_at)
    }

    /// `ended_at || created_at`, which the retention purge compares.
    fn timestamp(&self) -> DateTime<Utc> {
        self.ended_at.unwrap_or(self.created_at)
    }
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ButtonRecord {
    id: String,
    name: String,
    secret_hex: String,
    last_counter: u64,
    paired_at: DateTime<Utc>,
    #[serde(default)]
    last_seen_at: Option<DateTime<Utc>>,
}

#[derive(Serialize, Deserialize)]
struct Snapshot {
    version: u32,
    alarms: Vec<Alarm>,
    sessions: Vec<SessionRecord>,
    buttons: Vec<ButtonRecord>,
    /// The stored preference; `Settings` defaults it to true.
    #[serde(default = "default_true")]
    smartphone_dismiss_enabled: bool,
}

struct ActiveSession {
    core: WakeSession,
    alarm: Alarm,
    test_mode: bool,
    smartphone_dismiss_allowed: bool,
}

struct ScheduleEntry {
    alarm_id: String,
    scheduled_for: DateTime<Utc>,
    starts_at: DateTime<Utc>,
}

struct Pairing {
    deadline_ms: u64,
    expires_at: DateTime<Utc>,
}

/// A session the scheduler could not start (`{reason, alarm_id, occurrence}`).
struct SchedulerError {
    reason: &'static str,
    alarm_id: String,
    scheduled_for: DateTime<Utc>,
}

pub struct Device {
    pub(crate) platform: Platform,
    /// Sorted by local time then id (`sorted_alarms/1`).
    alarms: Vec<Alarm>,
    sessions: Vec<SessionRecord>,
    buttons: Vec<ButtonRecord>,
    /// The stored preference; [`Device::smartphone_dismiss_enabled`] applies
    /// the platform gate.
    smartphone_dismiss_setting: bool,
    active: Option<ActiveSession>,
    schedule: Vec<ScheduleEntry>,
    pairing: Option<Pairing>,
    /// Id of the session that was running when the device restarted, resumed
    /// or expired on the first trusted tick (`SessionRecovery`).
    recovery: Option<String>,
    /// Side effects of [`Device::refresh_schedule`], returned by the next tick.
    pending: Outcome,
    /// Monotonic time of the last retention purge.
    last_purge_ms: Option<u64>,
    /// `Scheduler` state reported by [`Device::scheduler_status`].
    last_tick_at: Option<DateTime<Utc>>,
    scheduler_errors: Vec<SchedulerError>,
    triggers: u64,
    pub(crate) light: Option<LightScene>,
    pub(crate) cache: CommandCache,
    extra_sounds: Vec<String>,
}

impl Device {
    pub fn new(platform: Platform) -> Self {
        Self {
            platform,
            alarms: Vec::new(),
            sessions: Vec::new(),
            buttons: Vec::new(),
            smartphone_dismiss_setting: true,
            active: None,
            schedule: Vec::new(),
            pairing: None,
            recovery: None,
            pending: Outcome::default(),
            last_purge_ms: None,
            last_tick_at: None,
            scheduler_errors: Vec::new(),
            triggers: 0,
            light: None,
            cache: CommandCache::default(),
            extra_sounds: Vec::new(),
        }
    }

    /// Restores the state saved by [`Device::snapshot`]. A session that was
    /// still running resumes on the first trusted tick under its own id, with
    /// its audible time, snooze count and snooze deadline, or is recorded
    /// `timed_out` / `expired_during_restart` once older than the maximum
    /// session (`SessionRecovery`).
    pub fn restore(platform: Platform, snapshot: &[u8]) -> core::result::Result<Self, SnapshotError> {
        let snapshot: Snapshot = serde_json::from_slice(snapshot).map_err(|_| SnapshotError)?;
        if snapshot.version != SNAPSHOT_VERSION {
            return Err(SnapshotError);
        }
        let mut device = Self::new(platform);
        device.alarms = snapshot.alarms;
        device.sort_alarms();
        device.sessions = snapshot.sessions;
        device.buttons = snapshot.buttons;
        device.smartphone_dismiss_setting = snapshot.smartphone_dismiss_enabled;
        device.recovery = device
            .sessions
            .iter()
            .take(RECOVERY_WINDOW)
            .find(|record| ACTIVE_STATES.contains(&record.state.as_str()))
            .map(|record| record.id.clone());
        Ok(device)
    }

    /// JSON snapshot of everything that must survive a restart.
    pub fn snapshot(&self) -> Vec<u8> {
        let snapshot = Snapshot {
            version: SNAPSHOT_VERSION,
            alarms: self.alarms.clone(),
            sessions: self.sessions.clone(),
            buttons: self.buttons.clone(),
            smartphone_dismiss_enabled: self.smartphone_dismiss_setting,
        };
        serde_json::to_vec(&snapshot).expect("snapshot always serializes")
    }

    /// What the speaker should play, if an alarm is audible.
    pub fn audio(&self) -> Option<AudioOutput<'_>> {
        let active = self.active.as_ref()?;
        active.core.status.is_audible().then(|| {
            AudioOutput {
                sound_id: &active.core.current_sound_id,
                gain: active.core.current_gain,
            }
        })
    }

    // ----- Scheduler (`RobineWake.Scheduler`) -------------------------------

    /// Recomputes the next occurrence of every enabled alarm. Call it after
    /// the clock becomes trusted or jumps. An occurrence that went by beyond
    /// the catch-up window is recorded missed; that record is part of the
    /// next [`Device::tick`]'s outcome.
    pub fn refresh_schedule(&mut self, ctx: &Context) {
        let mut out = core::mem::take(&mut self.pending);
        self.refresh(ctx, &mut out);
        self.pending = out;
    }

    /// `Scheduler.refresh/1`.
    fn refresh(&mut self, ctx: &Context, out: &mut Outcome) {
        self.schedule.clear();
        let enabled: Vec<Alarm> = self.alarms.iter().filter(|alarm| alarm.enabled).cloned().collect();
        for alarm in enabled {
            // `maybe_record_expired_occurrence/2`, on every refresh whatever
            // the clock quality, as v1.
            self.record_expired_occurrence(&alarm, ctx, out);
            if !self.alarm(&alarm.id).is_some_and(|current| current.enabled) {
                continue;
            }
            let from = ctx.now - Duration::seconds(CATCH_UP_SECONDS + alarm.prewake_seconds);
            if let Some(occurrence) = alarm.next_occurrence(from) {
                self.schedule.push(entry_for(&alarm, occurrence.with_timezone(&Utc)));
            }
        }
    }

    /// The last occurrence before the catch-up window, if it is not older
    /// than the alarm and left no session, is recorded missed.
    fn record_expired_occurrence(&mut self, alarm: &Alarm, ctx: &Context, out: &mut Outcome) {
        let catch_up_start = ctx.now - Duration::seconds(CATCH_UP_SECONDS);
        let Some(previous) = alarm.previous_occurrence(catch_up_start) else {
            return;
        };
        let previous = previous.with_timezone(&Utc);
        if previous >= alarm.created_at && !self.session_recorded(&alarm.id, previous) {
            self.record_missed(alarm, previous, "catch_up_expired", ctx, out);
        }
    }

    /// `Scheduler.status_map/1`: whether alarms are armed, the next
    /// occurrence of each, the last tick, the start failures and the number
    /// of sessions started (scheduled and `alarm.trigger*`).
    pub fn scheduler_status(&self, ctx: &Context) -> Value {
        let next: Map<String, Value> = self
            .schedule
            .iter()
            .filter_map(|entry| {
                let alarm = self.alarm(&entry.alarm_id)?;
                let local = entry.scheduled_for.with_timezone(&alarm.tz());
                Some((entry.alarm_id.clone(), Value::String(iso8601(&local))))
            })
            .collect();
        let errors: Vec<Value> = self
            .scheduler_errors
            .iter()
            .map(|error| json!([error.reason, error.alarm_id, iso8601(&error.scheduled_for)]))
            .collect();
        json!({
            "state": if ctx.clock_trusted { "healthy" } else { "degraded" },
            "armed": ctx.clock_trusted,
            "next": next,
            "last_tick_at": self.last_tick_at.as_ref().map(iso8601),
            "errors": errors,
            "triggers": self.triggers,
        })
    }

    /// Advances the scheduler and the active session. Call it about once a
    /// second.
    pub fn tick(&mut self, ctx: &Context) -> Outcome {
        let mut out = core::mem::take(&mut self.pending);
        self.last_tick_at = Some(seconds(ctx.now));
        // Settings.init/1 purges and SessionRecovery runs at boot whatever
        // the clock quality; only Scheduler.tick/1 waits for a trusted clock.
        self.purge_sessions(ctx, &mut out);
        self.recover(ctx, &mut out);
        if ctx.clock_trusted {
            let now = ctx.now;
            let (due, pending): (Vec<_>, Vec<_>) = core::mem::take(&mut self.schedule)
                .into_iter()
                .partition(|entry| entry.starts_at <= now);
            self.schedule = pending;
            for entry in due {
                self.fire(entry, ctx, &mut out);
            }
        }
        self.tick_session(ctx, &mut out);
        if self
            .pairing
            .as_ref()
            .is_some_and(|pairing| ctx.monotonic_ms >= pairing.deadline_ms)
        {
            self.pairing = None;
        }
        out
    }

    fn fire(&mut self, entry: ScheduleEntry, ctx: &Context, out: &mut Outcome) {
        let Some(alarm) = self.alarm(&entry.alarm_id).cloned() else {
            return;
        };

        if self.session_recorded(&alarm.id, entry.scheduled_for) {
            // Already rang, e.g. before a restart.
        } else if (ctx.now - entry.scheduled_for).num_seconds() > CATCH_UP_SECONDS {
            self.record_missed(&alarm, entry.scheduled_for, "catch_up_expired", ctx, out);
        } else if self
            .start_session(alarm.clone(), entry.scheduled_for, false, false, ctx, out)
            .is_ok()
        {
            self.triggers += 1;
            if alarm.one_shot_date.is_some() {
                self.disable_alarm(&alarm.id, out);
            }
        } else {
            self.record_missed(&alarm, entry.scheduled_for, "another_session_active", ctx, out);
            self.scheduler_errors.insert(
                0,
                SchedulerError {
                    reason: "active_session",
                    alarm_id: alarm.id.clone(),
                    scheduled_for: entry.scheduled_for,
                },
            );
            self.scheduler_errors.truncate(MAX_SCHEDULER_ERRORS);
        }

        if alarm.enabled && alarm.one_shot_date.is_none() {
            // Never from before the catch-up window `refresh` uses: after a
            // clock jump (a Pi booting in 1970, then NTP) walking the
            // occurrences one by one records a missed session per day and
            // publishes `state.changed` on every tick for hours.
            let from = (entry.scheduled_for + Duration::seconds(1))
                .max(ctx.now - Duration::seconds(CATCH_UP_SECONDS + alarm.prewake_seconds));
            if let Some(next) = alarm.next_occurrence(from) {
                self.schedule.push(entry_for(&alarm, next.with_timezone(&Utc)));
            }
        }
    }

    /// `SessionRecovery.run/0`: a session younger than `max_session_ms`
    /// whose alarm still exists resumes (`WakeSession.restore/2`), any other
    /// is recorded expired.
    fn recover(&mut self, ctx: &Context, out: &mut Outcome) {
        let Some(id) = self.recovery.take() else {
            return;
        };
        let Some(record) = self.sessions.iter().find(|record| record.id == id).cloned() else {
            return;
        };
        if self.active.is_some() {
            // `{:error, :active_session}`: the record is left as it is.
            return;
        }
        let now = seconds(ctx.now);
        let age_ms = (ctx.now - record.started()).num_milliseconds();
        let alarm = self.alarm(&record.alarm_id).cloned();
        match alarm {
            Some(alarm) if (0..=MAX_SESSION_MS).contains(&age_ms) => self.resume_session(alarm, record, now, out),
            _ => {
                self.update_record(&id, |record| {
                    record.state = "timed_out".into();
                    record.terminal_reason = Some("expired_during_restart".into());
                    record.ended_at = Some(now);
                });
                out.changed(SESSION_CHANGED);
            }
        }
    }

    fn resume_session(&mut self, alarm: Alarm, record: SessionRecord, now: DateTime<Utc>, out: &mut Outcome) {
        let test_mode = record.test_mode;
        let smartphone_dismiss_allowed = test_mode || self.smartphone_dismiss_enabled();
        let mut config = SessionConfig::from_alarm(&alarm, record.id.clone(), record.scheduled_for);
        config.remote_dismiss_enabled = smartphone_dismiss_allowed && self.platform.remote_dismiss_enabled;
        config.test_mode = test_mode;
        let snoozed_until = record.snooze_until_utc.filter(|_| record.state == "snoozed");
        let (core, effects) = WakeSession::restore(
            record.id.clone(),
            config,
            record.scheduled_for,
            record.started(),
            record.audible_ms,
            record.snooze_count.unwrap_or(0),
            snoozed_until,
            now,
        );
        light_effects(&effects, out);
        self.active = Some(ActiveSession {
            core,
            alarm,
            test_mode,
            smartphone_dismiss_allowed,
        });
        self.sync_record();
        out.changed(SESSION_CHANGED);
    }

    /// `Settings.purge_sessions/1`, at boot then every 24 hours.
    fn purge_sessions(&mut self, ctx: &Context, out: &mut Outcome) {
        let due = self
            .last_purge_ms
            .is_none_or(|last| ctx.monotonic_ms.saturating_sub(last) >= PURGE_INTERVAL_MS);
        if !due {
            return;
        }
        self.last_purge_ms = Some(ctx.monotonic_ms);
        let cutoff = ctx.now - Duration::days(SESSION_RETENTION_DAYS);
        let before = self.sessions.len();
        self.sessions.retain(|record| record.timestamp() >= cutoff);
        if self.sessions.len() != before {
            out.persist = true;
        }
    }

    fn session_recorded(&self, alarm_id: &str, scheduled_for: DateTime<Utc>) -> bool {
        self.sessions
            .iter()
            .any(|record| record.alarm_id == alarm_id && record.scheduled_for == scheduled_for)
    }

    fn record_missed(
        &mut self,
        alarm: &Alarm,
        scheduled_for: DateTime<Utc>,
        reason: &str,
        ctx: &Context,
        out: &mut Outcome,
    ) {
        // `record_missed_if_current/4`: only for the alarm as it is now.
        let current = self
            .alarm(&alarm.id)
            .is_some_and(|current| current.enabled && current.revision == alarm.revision);
        if !current || self.session_recorded(&alarm.id, scheduled_for) {
            return;
        }
        let now = seconds(ctx.now);
        self.push_record(SessionRecord {
            id: robine_core::alarm::generate_id(),
            alarm_id: alarm.id.clone(),
            scheduled_for,
            created_at: now,
            state: "missed".into(),
            test_mode: false,
            snooze_count: None,
            terminal_reason: Some(reason.into()),
            ended_at: Some(now),
            started_at: None,
            audio_phase: None,
            audible_ms: None,
            snooze_until_utc: None,
            audio_error: None,
        });
        if alarm.one_shot_date.is_some() {
            self.disable_alarm(&alarm.id, out);
        }
        out.changed(STATE_CHANGED);
    }

    fn disable_alarm(&mut self, alarm_id: &str, out: &mut Outcome) {
        if let Some(alarm) = self.alarms.iter_mut().find(|alarm| alarm.id == alarm_id) {
            alarm.enabled = false;
            alarm.revision += 1;
            out.changed(STATE_CHANGED);
        }
    }

    fn sort_alarms(&mut self) {
        self.alarms
            .sort_by(|left, right| (left.local_time, &left.id).cmp(&(right.local_time, &right.id)));
    }

    // ----- Alarms (`RobineWake.Settings`) -----------------------------------

    pub fn alarms(&self) -> &[Alarm] {
        &self.alarms
    }

    pub(crate) fn alarm(&self, id: &str) -> Option<&Alarm> {
        self.alarms.iter().find(|alarm| alarm.id == id)
    }

    pub(crate) fn create_alarm(&mut self, attrs: &Value, ctx: &Context, out: &mut Outcome) -> Result<Alarm> {
        let alarm = Alarm::new(attrs, seconds(ctx.now))?;
        self.validate_sounds(&alarm)?;
        if self.alarm(&alarm.id).is_some() {
            return Err(Error::Code("already_exists"));
        }
        if self.alarms.len() >= self.platform.limits.max_alarms {
            return Err(validation("alarm", "the device holds no more alarms"));
        }
        self.alarms.push(alarm.clone());
        self.sort_alarms();
        self.alarm_changed(ctx, out);
        Ok(alarm)
    }

    pub(crate) fn update_alarm(
        &mut self,
        id: &str,
        attrs: &Map<String, Value>,
        ctx: &Context,
        out: &mut Outcome,
    ) -> Result<Alarm> {
        let index = self.alarm_index(id)?;
        let current = &self.alarms[index];
        check_revision(current, attrs.get("revision"))?;

        let mut merged = current.to_map();
        for (key, value) in attrs {
            merged.insert(key.clone(), value.clone());
        }
        merged.insert("revision".into(), json!(current.revision + 1));
        let alarm = Alarm::new(&Value::Object(merged), seconds(ctx.now))?;
        self.validate_sounds(&alarm)?;

        self.alarms[index] = alarm.clone();
        self.sort_alarms();
        self.alarm_changed(ctx, out);
        Ok(alarm)
    }

    pub(crate) fn delete_alarm(&mut self, id: &str, revision: &Value, ctx: &Context, out: &mut Outcome) -> Result<()> {
        let index = self.alarm_index(id)?;
        check_revision(&self.alarms[index], Some(revision))?;
        self.alarms.remove(index);
        self.alarm_changed(ctx, out);
        Ok(())
    }

    fn alarm_index(&self, id: &str) -> Result<usize> {
        self.alarms
            .iter()
            .position(|alarm| alarm.id == id)
            .ok_or(Error::Code("not_found"))
    }

    fn alarm_changed(&mut self, ctx: &Context, out: &mut Outcome) {
        self.refresh(ctx, out);
        out.changed(STATE_CHANGED);
    }

    fn validate_sounds(&self, alarm: &Alarm) -> Result<()> {
        if !self.sound_available(&alarm.sound_id) {
            return Err(validation("sound_id", "does not reference an available validated sound"));
        }
        if !self.sound_available(&alarm.strong_sound_id) {
            return Err(validation(
                "strong_sound_id",
                "does not reference an available validated sound",
            ));
        }
        Ok(())
    }

    fn sound_available(&self, id: &str) -> bool {
        id == "default"
            || self.platform.sounds.iter().any(|sound| sound.id == id)
            || self.extra_sounds.iter().any(|extra| extra == id)
    }

    /// Sounds the host found at run time (imported on the Raspberry Pi),
    /// which alarms may reference besides the platform's.
    pub fn set_extra_sounds(&mut self, ids: Vec<String>) {
        self.extra_sounds = ids;
    }

    // ----- Nap (`RobineWake.Nap`) --------------------------------------------

    pub(crate) fn start_nap(&mut self, minutes: &Value, ctx: &Context, out: &mut Outcome) -> Result<Alarm> {
        let minutes = minutes
            .as_u64()
            .filter(|minutes| (1..=u64::from(robine_core::nap::MAXIMUM_MINUTES)).contains(minutes))
            .ok_or_else(|| validation("duration_minutes", "must be between 1 and 180"))?;
        let template = robine_core::select_template_alarm(&self.alarms).cloned();
        let payload = robine_core::build_nap_payload(minutes as u32, template.as_ref(), ctx.now)?;

        match self.alarm(robine_core::NAP_ALARM_ID).map(|nap| nap.revision) {
            Some(revision) => {
                let mut attrs = payload.as_object().cloned().unwrap_or_default();
                attrs.insert("revision".into(), json!(revision));
                self.update_alarm(robine_core::NAP_ALARM_ID, &attrs, ctx, out)
            }
            None => self.create_alarm(&payload, ctx, out),
        }
    }

    pub(crate) fn cancel_nap(&mut self, ctx: &Context, out: &mut Outcome) -> Result<()> {
        match self.alarm(robine_core::NAP_ALARM_ID).map(|nap| nap.revision) {
            Some(revision) => self.delete_alarm(robine_core::NAP_ALARM_ID, &json!(revision), ctx, out),
            None => Ok(()),
        }
    }

    // ----- Wake sessions (`RobineWake.WakeSession`) --------------------------

    pub(crate) fn start_session(
        &mut self,
        alarm: Alarm,
        scheduled_for: DateTime<Utc>,
        test_mode: bool,
        strong: bool,
        ctx: &Context,
        out: &mut Outcome,
    ) -> Result<()> {
        if self.active.is_some() {
            return Err(Error::Code("active_session"));
        }
        let now = seconds(ctx.now);
        let id = robine_core::alarm::generate_id();
        let smartphone_dismiss_allowed = test_mode || self.smartphone_dismiss_enabled();
        let mut config = SessionConfig::from_alarm(&alarm, id.clone(), scheduled_for);
        config.remote_dismiss_enabled =
            smartphone_dismiss_allowed && self.platform.remote_dismiss_enabled;
        config.test_mode = test_mode;
        // `alarm.trigger_strong` starts directly in the strong phase.
        if strong {
            config.start_phase = AudioPhase::Strong;
        }
        let mut core = WakeSession::new(id.clone(), config, scheduled_for);
        let effects = core
            .step(SessionEvent::Start, now)
            .map_err(|_| Error::Code("invalid_state"))?;
        light_effects(&effects, out);

        self.push_record(SessionRecord {
            id,
            alarm_id: alarm.id.clone(),
            scheduled_for,
            created_at: now,
            state: "starting".into(),
            test_mode,
            snooze_count: Some(0),
            terminal_reason: None,
            ended_at: None,
            started_at: Some(now),
            audio_phase: None,
            audible_ms: None,
            snooze_until_utc: None,
            audio_error: None,
        });
        self.active = Some(ActiveSession {
            core,
            alarm,
            test_mode,
            smartphone_dismiss_allowed,
        });
        self.sync_record();
        out.changed(SESSION_CHANGED);
        Ok(())
    }

    pub(crate) fn trigger_alarm(&mut self, id: &str, strong: bool, ctx: &Context, out: &mut Outcome) -> Result<()> {
        let alarm = self.alarm(id).cloned().ok_or(Error::Code("not_found"))?;
        let scheduled_for = if strong {
            seconds(ctx.now)
        } else {
            seconds(ctx.now) + Duration::seconds(alarm.prewake_seconds)
        };
        self.start_session(alarm, scheduled_for, true, strong, ctx, out)?;
        self.triggers += 1;
        Ok(())
    }

    fn tick_session(&mut self, ctx: &Context, out: &mut Outcome) {
        let now = seconds(ctx.now);
        let Some(active) = self.active.as_mut() else {
            return;
        };
        let before = (active.core.status, active.core.audio_phase);
        if let Ok(effects) = active.core.step(SessionEvent::Tick(now), now) {
            light_effects(&effects, out);
        }
        let after = (active.core.status, active.core.audio_phase);
        if before != after {
            self.session_changed(now, out);
        }
    }

    /// `WakeSession.audio_failed/1`: the speaker could not play the alarm
    /// (after the driver's retries, `AUDIO_RETRY_DELAYS_MS`).
    pub fn audio_failed(&mut self, reason: &str, ctx: &Context) -> Outcome {
        let mut out = Outcome::default();
        let now = seconds(ctx.now);
        if let Some(active) = self.active.as_mut() {
            let event = SessionEvent::AudioFailed { reason: reason.into() };
            if let Ok(effects) = active.core.step(event, now) {
                light_effects(&effects, &mut out);
                if !effects.is_empty() {
                    self.session_changed(now, &mut out);
                }
            }
        }
        out
    }

    /// Records the state of the active session, or ends it once terminal.
    fn session_changed(&mut self, now: DateTime<Utc>, out: &mut Outcome) {
        let Some(active) = self.active.as_ref() else {
            return;
        };
        if active.core.status.is_terminal() {
            self.finish(now, out);
        } else {
            self.sync_record();
            out.changed(SESSION_CHANGED);
        }
    }

    /// `persist_state/1`: the running session's state into its record.
    fn sync_record(&mut self) {
        let Some(active) = self.active.as_ref() else {
            return;
        };
        let core = &active.core;
        let (id, state, phase) = (core.id.clone(), core.status.as_str(), core.audio_phase.as_str());
        let (count, audible, until, error) =
            (core.snooze_count, core.audible_ms, core.snoozed_until, core.audio_error.clone());
        self.update_record(&id, |record| {
            record.state = state.into();
            record.snooze_count = Some(count);
            record.audio_phase = Some(phase.into());
            record.audible_ms = Some(audible);
            record.snooze_until_utc = until;
            record.audio_error = error;
        });
    }

    pub(crate) fn snooze(&mut self, ctx: &Context, out: &mut Outcome) -> Result<Value> {
        let now = seconds(ctx.now);
        let active = self.active.as_mut().ok_or(Error::Code("no_active_session"))?;
        let effects = active
            .core
            .step(SessionEvent::Snooze, now)
            .map_err(|error| Error::Code(error.code()))?;
        light_effects(&effects, out);

        let dto = session_dto(active);
        if effects.is_empty() {
            // Already snoozed.
            return Ok(dto);
        }
        self.sync_record();
        out.changed(SESSION_CHANGED);
        Ok(dto)
    }

    pub(crate) fn dismiss(&mut self, origin: DismissOrigin, ctx: &Context, out: &mut Outcome) -> Result<Value> {
        let now = seconds(ctx.now);
        let Some(active) = self.active.as_mut() else {
            return Ok(json!({ "state": "idle", "terminal_reason": "already_inactive" }));
        };
        let effects = active
            .core
            .step(SessionEvent::Dismiss { source: origin.source() }, now)
            .map_err(|error: SessionError| Error::Code(error.code()))?;
        light_effects(&effects, out);
        Ok(self.finish(now, out))
    }

    /// `complete/2`: the terminal state, reason and end time are recorded.
    fn finish(&mut self, now: DateTime<Utc>, out: &mut Outcome) -> Value {
        self.sync_record();
        let active = self.active.take().expect("finish requires an active session");
        let reason = active.core.terminal_reason.map(|reason| reason.as_str());
        let ended_at = active.core.ended_at.unwrap_or(now);
        self.update_record(&active.core.id, |record| {
            record.terminal_reason = reason.map(Into::into);
            record.ended_at = Some(ended_at);
        });
        out.changed(SESSION_CHANGED);
        session_dto(&active)
    }

    /// Id of the running wake session, which owns the speaker.
    pub fn active_session_id(&self) -> Option<&str> {
        self.active.as_ref().map(|active| active.core.id.as_str())
    }

    pub fn active_session(&self) -> Value {
        self.active
            .as_ref()
            .map_or(Value::Null, session_dto)
    }

    pub fn recent_sessions(&self, limit: usize) -> Vec<Value> {
        self.sessions
            .iter()
            .take(limit)
            .map(|record| match serde_json::to_value(record) {
                Ok(Value::Object(map)) => dto::select(&map, dto::SESSION_KEYS),
                _ => Value::Null,
            })
            .collect()
    }

    /// `Settings.erase_history/0` empties the history, the running
    /// session's record included: it is no longer recorded.
    pub(crate) fn erase_history(&mut self, out: &mut Outcome) {
        self.sessions.clear();
        out.changed(STATE_CHANGED);
    }

    fn push_record(&mut self, record: SessionRecord) {
        self.sessions.insert(0, record);
        self.sessions.truncate(self.platform.limits.max_history.max(1));
    }

    fn update_record(&mut self, id: &str, update: impl FnOnce(&mut SessionRecord)) {
        if let Some(record) = self.sessions.iter_mut().find(|record| record.id == id) {
            update(record);
        }
    }

    // ----- Smartphone dismiss setting ----------------------------------------

    pub fn smartphone_dismiss(&self) -> Value {
        json!({
            "enabled": self.smartphone_dismiss_enabled(),
            "locked": self.smartphone_dismiss_locked(),
        })
    }

    /// `Settings.smartphone_dismiss_enabled/0`: the stored preference (true
    /// by default) behind the platform gate.
    pub fn smartphone_dismiss_enabled(&self) -> bool {
        self.platform.remote_dismiss_enabled && self.smartphone_dismiss_setting
    }

    fn smartphone_dismiss_locked(&self) -> bool {
        !self.platform.remote_dismiss_enabled || self.active.is_some()
    }

    pub(crate) fn set_smartphone_dismiss(&mut self, enabled: bool, out: &mut Outcome) -> Result<Value> {
        if self.smartphone_dismiss_locked() {
            return Err(Error::Code("smartphone_dismiss_setting_locked"));
        }
        self.smartphone_dismiss_setting = enabled;
        out.changed(STATE_CHANGED);
        Ok(json!({ "enabled": enabled, "locked": false }))
    }

    // ----- Remote button (`RobineWake.RemoteButton`) -------------------------

    pub fn remote_button_status(&self, ctx: &Context) -> Value {
        let pairing_active = self.pairing_active(ctx);
        let mut buttons: Vec<&ButtonRecord> = self.buttons.iter().collect();
        buttons.sort_by(|left, right| (&left.name, &left.id).cmp(&(&right.name, &right.id)));
        let buttons: Vec<Value> = buttons
            .into_iter()
            .map(|button| {
                json!({
                    "id": button.id,
                    "name": button.name,
                    "last_counter": button.last_counter,
                    "paired_at": iso8601(&button.paired_at),
                    "last_seen_at": button.last_seen_at.as_ref().map(iso8601),
                })
            })
            .collect();
        let mut status = json!({
            "state": if self.buttons.is_empty() { "unpaired" } else { "available" },
            "transport": "wifi",
            "protocol": MAC_DOMAIN,
            "security": "hmac_sha256_counter",
            "buttons": buttons,
            "pairing": {
                "active": pairing_active,
                "expires_at": self
                    .pairing
                    .as_ref()
                    .filter(|_| pairing_active)
                    .map(|pairing| iso8601(&pairing.expires_at)),
            },
        });
        if let RemoteButtonTransport::Lora { frequency_hz } = self.platform.remote_button_transport {
            status["transport"] = json!("lora");
            status["frequency_hz"] = json!(frequency_hz);
        }
        status
    }

    fn pairing_active(&self, ctx: &Context) -> bool {
        self.pairing
            .as_ref()
            .is_some_and(|pairing| ctx.monotonic_ms < pairing.deadline_ms)
    }

    pub(crate) fn begin_pairing(&mut self, seconds_value: Option<&Value>, ctx: &Context, out: &mut Outcome) -> Result<Value> {
        let duration = match seconds_value {
            None => 120,
            Some(value) => value
                .as_u64()
                .filter(|seconds| (MIN_PAIRING_SECONDS..=MAX_PAIRING_SECONDS).contains(seconds))
                .ok_or(Error::Code("invalid_pairing_duration"))?,
        };
        self.pairing = Some(Pairing {
            deadline_ms: ctx.monotonic_ms + duration * 1_000,
            expires_at: seconds(ctx.now) + Duration::seconds(duration as i64),
        });
        out.publish(STATE_CHANGED);
        Ok(self.remote_button_status(ctx))
    }

    pub(crate) fn pair_button(&mut self, id: &str, name: &str, ctx: &Context, out: &mut Outcome) -> Result<Value> {
        if !self.pairing_active(ctx) {
            return Err(Error::Code("pairing_window_closed"));
        }
        validate_button_id(id)?;
        let name = name.trim();
        if !(1..=64).contains(&name.chars().count()) {
            return Err(Error::Code("invalid_button_name"));
        }

        let mut secret = [0u8; 32];
        robine_core::random::fill(&mut secret);
        let secret_hex = hex::encode(secret);
        self.buttons.retain(|button| button.id != id);
        self.buttons.push(ButtonRecord {
            id: id.into(),
            name: name.into(),
            secret_hex: secret_hex.clone(),
            last_counter: 0,
            paired_at: seconds(ctx.now),
            last_seen_at: None,
        });
        self.pairing = None;
        out.changed(STATE_CHANGED);
        Ok(json!({
            "button_id": id,
            "algorithm": "hmac-sha256",
            "protocol": MAC_DOMAIN,
            "secret_hex": secret_hex,
            "next_counter": 1,
        }))
    }

    pub(crate) fn remove_button(&mut self, id: &str, out: &mut Outcome) -> Result<()> {
        let index = self
            .buttons
            .iter()
            .position(|button| button.id == id)
            .ok_or(Error::Code("remote_button_not_paired"))?;
        self.buttons.remove(index);
        out.changed(STATE_CHANGED);
        Ok(())
    }

    pub(crate) fn remote_dismiss(&mut self, body: &Map<String, Value>, ctx: &Context, out: &mut Outcome) -> Result<Value> {
        let id = body
            .get("button_id")
            .and_then(Value::as_str)
            .ok_or(Error::Code("invalid_button_id"))?;
        validate_button_id(id)?;
        let counter = body
            .get("counter")
            .and_then(Value::as_u64)
            .filter(|counter| (1..=MAX_COUNTER).contains(counter))
            .ok_or(Error::Code("invalid_remote_button_counter"))?;
        let mac = body
            .get("mac")
            .and_then(Value::as_str)
            .filter(|mac| mac.len() == 64 && mac.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .ok_or(Error::Code("invalid_remote_button_signature"))?;

        let button = self
            .buttons
            .iter_mut()
            .find(|button| button.id == id)
            .ok_or(Error::Code("remote_button_not_paired"))?;
        let secret = hex::decode(&button.secret_hex).map_err(|_| Error::Code("invalid_remote_button_secret"))?;
        let expected = robine_core::remote_button::compute_dismiss_hmac(&secret, id, counter)
            .map_err(|_| Error::Code("invalid_remote_button_secret"))?;
        if !constant_time_eq(expected.as_bytes(), mac.to_ascii_lowercase().as_bytes()) {
            return Err(Error::Code("invalid_remote_button_signature"));
        }

        let previous = button.last_counter;
        if counter < previous {
            return Err(Error::Code("remote_button_replay"));
        }
        if counter == previous {
            return Ok(json!({ "accepted": true, "duplicate": true, "button_id": id, "counter": counter }));
        }
        // ACC-002.3: the counter is persisted together with the dismissal.
        button.last_counter = counter;
        button.last_seen_at = Some(seconds(ctx.now));
        out.changed(STATE_CHANGED);

        let session = self.dismiss(DismissOrigin::RemoteButton, ctx, out)?;
        Ok(json!({
            "accepted": true,
            "duplicate": false,
            "button_id": id,
            "counter": counter,
            "session": session,
        }))
    }

    // ----- Factory reset ------------------------------------------------------

    /// `Settings.reset/0` and `RemoteButton.reset/0`: alarms, history,
    /// buttons and settings go, the pairing window closes. A running session
    /// keeps ringing until it is stopped, as the Elixir `WakeSession` process
    /// outlives the reset; the idempotency cache stays (`CommandCache`).
    pub(crate) fn factory_reset(&mut self, ctx: &Context, out: &mut Outcome) {
        self.alarms.clear();
        self.sessions.clear();
        self.buttons.clear();
        self.smartphone_dismiss_setting = true;
        self.pairing = None;
        self.recovery = None;
        self.refresh(ctx, out);
        out.changed(STATE_CHANGED);
        out.publish(SESSION_CHANGED);
    }
}

fn entry_for(alarm: &Alarm, scheduled_for: DateTime<Utc>) -> ScheduleEntry {
    ScheduleEntry {
        alarm_id: alarm.id.clone(),
        scheduled_for,
        starts_at: scheduled_for - Duration::seconds(alarm.prewake_seconds),
    }
}

fn check_revision(alarm: &Alarm, requested: Option<&Value>) -> Result<()> {
    if requested.and_then(Value::as_i64) == Some(alarm.revision) {
        Ok(())
    } else {
        Err(Error::Code("revision_conflict"))
    }
}

fn validate_button_id(id: &str) -> Result<()> {
    let valid = (1..=48).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-');
    if valid {
        Ok(())
    } else {
        Err(Error::Code("invalid_button_id"))
    }
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0
}

fn seconds(datetime: DateTime<Utc>) -> DateTime<Utc> {
    datetime.with_nanosecond(0).unwrap_or(datetime)
}

/// `session_dto/1` of the `WakeSession` public state, which has neither
/// `created_at` nor `ended_at`.
fn session_dto(active: &ActiveSession) -> Value {
    let map = json!({
        "id": active.core.id,
        "alarm_id": active.alarm.id,
        "state": active.core.status.as_str(),
        "terminal_reason": active.core.terminal_reason.map(|reason| reason.as_str()),
        "audio_phase": active.core.audio_phase.as_str(),
        "current_gain": active.core.current_gain,
        "snooze_count": active.core.snooze_count,
        "smartphone_dismiss_allowed": active.smartphone_dismiss_allowed,
        "test_mode": active.test_mode,
    });
    match map {
        Value::Object(map) => dto::select(&map, dto::SESSION_KEYS),
        _ => unreachable!(),
    }
}
