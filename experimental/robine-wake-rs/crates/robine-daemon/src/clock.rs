//! `RobineWake.ClockQuality` (PLT-003): without a hardware RTC the board
//! boots with an untrusted clock; NTP (`auto_confirm_ntp`) or the user
//! (`clock.confirm`) makes it trusted, and it stays so for the boot.

use std::sync::Mutex;

use chrono::{DateTime, Datelike, SecondsFormat, Utc};
use serde_json::{json, Value};

struct State {
    trusted: bool,
    source: &'static str,
    confirmed_at: Option<DateTime<Utc>>,
    reason: Option<&'static str>,
}

pub struct Clock {
    state: Mutex<State>,
    auto_confirm_ntp: bool,
}

impl Clock {
    /// `initial_time_quality` and `auto_confirm_ntp`.
    pub fn new(initially_trusted: bool, auto_confirm_ntp: bool) -> Self {
        Self {
            state: Mutex::new(State {
                trusted: initially_trusted,
                source: if initially_trusted { "configured" } else { "boot" },
                confirmed_at: None,
                reason: if initially_trusted { None } else { Some("confirmation_required") },
            }),
            auto_confirm_ntp,
        }
    }

    /// The device (`config/target.exs`: untrusted, confirmed by NTP) or a
    /// development host (`config/config.exs`: trusted).
    pub fn for_target(target: &str) -> Self {
        let device = target != "host";
        let trusted = match std::env::var("ROBINE_INITIAL_TIME_QUALITY").as_deref() {
            Ok("trusted") => true,
            Ok("untrusted") => false,
            _ => !device,
        };
        Self::new(trusted, device)
    }

    pub fn trusted(&self) -> bool {
        self.state.lock().unwrap().trusted
    }

    fn trust(&self, source: &'static str) {
        let mut state = self.state.lock().unwrap();
        *state = State { trusted: true, source, confirmed_at: Some(Utc::now()), reason: None };
    }

    /// `ClockQuality.confirm/0`.
    pub fn confirm(&self) {
        self.trust("user_confirmed");
    }

    /// The `NervesTime` subscription: trusts the clock once the kernel
    /// reports NTP synchronisation. True when that just happened.
    pub fn poll_ntp(&self) -> bool {
        if !self.auto_confirm_ntp || self.trusted() {
            return false;
        }
        // A clock before 2026 is the restored floor, never a synchronised one.
        if Utc::now().year() < 2026 || !is_kernel_clock_synchronized() {
            return false;
        }
        self.trust("ntp");
        true
    }

    /// `ClockQuality.status/0`.
    pub fn status(&self) -> Value {
        let state = self.state.lock().unwrap();
        json!({
            "state": if state.trusted { "healthy" } else { "degraded" },
            "quality": if state.trusted { "trusted" } else { "untrusted" },
            "trusted": state.trusted,
            "source": state.source,
            "confirmed_at": state.confirmed_at.map(|at| at.to_rfc3339_opts(SecondsFormat::Secs, true)),
            "reason": state.reason,
        })
    }
}

#[cfg(target_os = "linux")]
fn is_kernel_clock_synchronized() -> bool {
    unsafe {
        let mut t: libc::timex = std::mem::zeroed();
        let status = libc::adjtimex(&mut t);
        // adjtimex returns clock state:
        // TIME_OK = 0, TIME_INS = 1, TIME_DEL = 2, TIME_OOP = 3, TIME_WAIT = 4, TIME_BAD = 5
        // STA_UNSYNC is 0x0040.
        !(status < 0 || status == 5 || (t.status & 0x0040) != 0)
    }
}

#[cfg(not(target_os = "linux"))]
fn is_kernel_clock_synchronized() -> bool {
    // On non-Linux host development, assume synchronized for developer convenience
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_device_clock_waits_for_confirmation_then_stays_trusted() {
        let clock = Clock::new(false, false);
        assert_eq!(clock.status()["reason"], "confirmation_required");
        assert!(!clock.poll_ntp(), "auto_confirm_ntp is off");
        clock.confirm();
        assert!(clock.trusted());
        assert_eq!(clock.status()["source"], "user_confirmed");
        assert!(clock.status()["confirmed_at"].is_string());

        let host = Clock::new(true, false);
        assert_eq!(host.status()["source"], "configured");
    }
}
