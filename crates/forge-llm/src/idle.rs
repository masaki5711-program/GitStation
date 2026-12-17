//! The idle gate (ADR-0039 Amendment 2026-12-03, plan 23 §4.1): whether an
//! `Idle` request (the content translation) may start now. Pure — the
//! worker gathers an [`Observation`] (the gateway's queue, Kanflow's gate,
//! the local time) and asks [`IdleGate::check`]; when that passes it reads
//! `/api/ps` and asks [`check_resident`]; after the call it reports
//! [`IdleGate::record`].
//!
//! All must hold, in this order (the first that fails is the hold reason):
//! 1. the gateway is not paused or stopped;
//! 2. nothing waits in the gateway and nothing runs ([`Hold::QueueBusy`]);
//! 3. Kanflow is idle — busy holds; unreachable or no gate (`404`) allows
//!    the night window only ([`Hold::DaytimeWithoutGate`], plan 23 Q5),
//!    unless `daytime_without_gate` lets it run by day too (ADR-0043
//!    Amendment 2026-12-17: short calls under the day's duty cap, every
//!    other hold still applies);
//! 4. `quiet_after` since the last other inference ended;
//! 5. no backoff: the last idle call's Ollama-side wait was under
//!    `max_ollama_wait` and its speed at least the baseline divided by
//!    `slowdown_factor`, else someone else uses the GPU
//!    ([`Hold::GpuContended`], 1 min doubling to `max_backoff`); a timeout
//!    backs off the same way ([`Hold::Backoff`]);
//! 6. the duty cycle's rest after the last call (`elapsed × (100 / duty − 1)`,
//!    duty by day or by night) is over;
//! 7. the day's GPU budget is left;
//! 8. ([`check_resident`]) the configured model is loaded with the pinned
//!    digest and the configured context — a call never causes a reload and
//!    never uses another model.

use std::time::Duration;

use forge_core::llm::{ModelRef, ReplyTiming};
use tokio::time::Instant;

use crate::ollama::Resident;
use crate::sched::Kanflow;

/// The longest the hold reasons that need no clock ask the worker to wait.
pub const RECHECK: Duration = Duration::from_secs(5);
/// The wait after a model-not-loaded hold.
pub const NOT_LOADED_RECHECK: Duration = Duration::from_secs(60);
/// The first backoff (doubled per failure in a row).
pub const FIRST_BACKOFF: Duration = Duration::from_secs(60);

/// The gate's settings (`llm.translate.*`).
#[derive(Debug, Clone, PartialEq)]
pub struct IdleConfig {
    pub duty_day_percent: u32,
    pub duty_night_percent: u32,
    /// Kanflow unreachable or without a gate does not hold by day.
    pub daytime_without_gate: bool,
    /// Minutes after local midnight; the window wraps when start > end.
    pub night_start_min: u16,
    pub night_end_min: u16,
    pub quiet_after: Duration,
    pub daily_budget: Duration,
    pub slowdown_factor: f64,
    pub max_ollama_wait: Duration,
    pub max_backoff: Duration,
}

impl Default for IdleConfig {
    fn default() -> Self {
        Self {
            duty_day_percent: 15,
            duty_night_percent: 50,
            daytime_without_gate: false,
            night_start_min: 20 * 60,
            night_end_min: 7 * 60,
            quiet_after: Duration::from_secs(120),
            daily_budget: Duration::from_secs(2 * 60 * 60),
            slowdown_factor: 1.6,
            max_ollama_wait: Duration::from_secs(2),
            max_backoff: Duration::from_secs(30 * 60),
        }
    }
}

impl IdleConfig {
    /// Whether `minute` (after local midnight) is in the night window.
    pub fn is_night(&self, minute: u16) -> bool {
        let (s, e) = (self.night_start_min, self.night_end_min);
        if s == e {
            false
        } else if s < e {
            (s..e).contains(&minute)
        } else {
            minute >= s || minute < e
        }
    }

    /// Minutes from `minute` until the night window starts (0 inside it).
    fn minutes_to_night(&self, minute: u16) -> u16 {
        if self.is_night(minute) {
            0
        } else {
            (self.night_start_min + 24 * 60 - minute) % (24 * 60)
        }
    }

    fn duty(&self, night: bool) -> u32 {
        let pct = if night {
            self.duty_night_percent
        } else {
            self.duty_day_percent
        };
        pct.clamp(1, 100)
    }
}

/// Why an `Idle` request does not start (the doctor's "last hold").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Hold {
    Paused,
    QueueBusy,
    KanflowBusy,
    DaytimeWithoutGate,
    Quiet,
    GpuContended,
    Backoff,
    Duty,
    Budget,
    ModelNotLoaded,
}

impl Hold {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Paused => "paused",
            Self::QueueBusy => "queue_busy",
            Self::KanflowBusy => "kanflow_busy",
            Self::DaytimeWithoutGate => "daytime_without_gate",
            Self::Quiet => "quiet",
            Self::GpuContended => "gpu_contended",
            Self::Backoff => "backoff",
            Self::Duty => "duty",
            Self::Budget => "budget",
            Self::ModelNotLoaded => "model_not_loaded",
        }
    }
}

/// What the worker saw just now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Observation {
    /// Paused or stopped (digest mismatch).
    pub paused: bool,
    pub waiting: usize,
    pub running: usize,
    /// When the last non-idle request ended.
    pub last_other_end: Option<Instant>,
    pub kanflow: Kanflow,
    /// Local minutes after midnight (`maintenance.window_time_zone`).
    pub minute_of_day: u16,
    /// The local day (any monotonic day number): the budget's day.
    pub day: i64,
}

/// How one idle call ended.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CallOutcome {
    /// The model answered (whether or not the answer passed the checks).
    Answered {
        elapsed: Duration,
        timing: Option<ReplyTiming>,
    },
    /// The call hit its timeout.
    TimedOut { elapsed: Duration },
    /// Another failure (unreachable, an error status).
    Failed { elapsed: Duration },
}

impl CallOutcome {
    fn elapsed(&self) -> Duration {
        match *self {
            Self::Answered { elapsed, .. }
            | Self::TimedOut { elapsed }
            | Self::Failed { elapsed } => elapsed,
        }
    }
}

/// The gate's memory between calls.
#[derive(Debug, Clone)]
pub struct IdleGate {
    cfg: IdleConfig,
    rest_until: Option<Instant>,
    backoff_until: Option<(Instant, Hold)>,
    failures_in_row: u32,
    budget_day: Option<i64>,
    used_today: Duration,
    /// The best tokens per second seen on an uncontended call.
    baseline_tps: Option<f64>,
}

impl IdleGate {
    pub fn new(cfg: IdleConfig) -> Self {
        Self {
            cfg,
            rest_until: None,
            backoff_until: None,
            failures_in_row: 0,
            budget_day: None,
            used_today: Duration::ZERO,
            baseline_tps: None,
        }
    }

    /// Start from a measured baseline (the translate bench's median).
    #[must_use]
    pub fn with_baseline(mut self, tokens_per_second: f64) -> Self {
        self.baseline_tps = (tokens_per_second > 0.0).then_some(tokens_per_second);
        self
    }

    pub fn config(&self) -> &IdleConfig {
        &self.cfg
    }

    /// GPU time used by idle calls on `day`.
    pub fn used_on(&self, day: i64) -> Duration {
        if self.budget_day == Some(day) {
            self.used_today
        } else {
            Duration::ZERO
        }
    }

    /// The GPU time already used on `day` (read back after a restart).
    pub fn set_used(&mut self, day: i64, used: Duration) {
        self.budget_day = Some(day);
        self.used_today = used;
    }

    pub fn baseline(&self) -> Option<f64> {
        self.baseline_tps
    }

    /// May an idle call start? `Err((hold, wait))`: why not, and how long
    /// until asking again makes sense.
    pub fn check(&self, obs: &Observation, now: Instant) -> Result<(), (Hold, Duration)> {
        if obs.paused {
            return Err((Hold::Paused, RECHECK));
        }
        if obs.waiting > 0 || obs.running > 0 {
            return Err((Hold::QueueBusy, RECHECK));
        }
        let night = self.cfg.is_night(obs.minute_of_day);
        match obs.kanflow {
            Kanflow::Busy => return Err((Hold::KanflowBusy, RECHECK)),
            // `daytime_without_gate` relaxes only a server with no gate at
            // all: a configured gate that cannot be reached is no evidence
            // that the shared GPU is free, so the day still waits.
            Kanflow::Unreachable if !night => {
                let minutes = u64::from(self.cfg.minutes_to_night(obs.minute_of_day)).max(1);
                return Err((
                    Hold::DaytimeWithoutGate,
                    Duration::from_secs(minutes * 60).min(Duration::from_secs(15 * 60)),
                ));
            }
            Kanflow::NoGate if !night && !self.cfg.daytime_without_gate => {
                let minutes = u64::from(self.cfg.minutes_to_night(obs.minute_of_day)).max(1);
                return Err((
                    Hold::DaytimeWithoutGate,
                    Duration::from_secs(minutes * 60).min(Duration::from_secs(15 * 60)),
                ));
            }
            Kanflow::Idle | Kanflow::Unreachable | Kanflow::NoGate => {}
        }
        if let Some(end) = obs.last_other_end {
            let since = now.saturating_duration_since(end);
            if since < self.cfg.quiet_after {
                return Err((Hold::Quiet, self.cfg.quiet_after - since));
            }
        }
        if let Some((until, why)) = self.backoff_until {
            if now < until {
                return Err((why, until - now));
            }
        }
        if let Some(until) = self.rest_until {
            if now < until {
                return Err((Hold::Duty, until - now));
            }
        }
        if self.used_on(obs.day) >= self.cfg.daily_budget {
            let left = 24 * 60 - u64::from(obs.minute_of_day.min(24 * 60 - 1));
            return Err((Hold::Budget, Duration::from_secs(left * 60)));
        }
        Ok(())
    }

    /// A call ended at `now` (`night`: the duty of the night applies; `day`:
    /// the budget's day).
    pub fn record(&mut self, outcome: CallOutcome, now: Instant, night: bool, day: i64) {
        let elapsed = outcome.elapsed();
        if self.budget_day != Some(day) {
            self.budget_day = Some(day);
            self.used_today = Duration::ZERO;
        }
        self.used_today += elapsed;
        let duty = self.cfg.duty(night);
        let rest = elapsed.mul_f64(100.0 / f64::from(duty) - 1.0);
        self.rest_until = Some(now + rest);
        let trouble = match outcome {
            CallOutcome::Answered { elapsed, timing } => self.contended(elapsed, timing),
            CallOutcome::TimedOut { .. } | CallOutcome::Failed { .. } => Some(Hold::Backoff),
        };
        match trouble {
            None => {
                self.failures_in_row = 0;
                self.backoff_until = None;
            }
            Some(why) => {
                self.failures_in_row = self.failures_in_row.saturating_add(1);
                let factor = 2u32.saturating_pow(self.failures_in_row.saturating_sub(1).min(16));
                let wait = FIRST_BACKOFF
                    .saturating_mul(factor)
                    .min(self.cfg.max_backoff);
                self.backoff_until = Some((now + wait, why));
            }
        }
    }

    /// `Some(GpuContended)` when the answer shows another user of the GPU;
    /// an uncontended call raises the baseline.
    fn contended(&mut self, elapsed: Duration, timing: Option<ReplyTiming>) -> Option<Hold> {
        let timing = timing?;
        let outside = elapsed.saturating_sub(timing.total);
        if outside >= self.cfg.max_ollama_wait {
            return Some(Hold::GpuContended);
        }
        let tps = timing.tokens_per_second()?;
        match self.baseline_tps {
            Some(base) if tps < base / self.cfg.slowdown_factor => Some(Hold::GpuContended),
            Some(base) => {
                self.baseline_tps = Some(base.max(tps));
                None
            }
            None => {
                self.baseline_tps = Some(tps);
                None
            }
        }
    }
}

/// Whether the resident model (`/api/ps`) is the configured one, with the
/// pinned digest and the configured context ([`Hold::ModelNotLoaded`]
/// otherwise: never cause a load or a reload).
pub fn check_resident(
    resident: Option<&Resident>,
    model: &ModelRef,
    num_ctx: u32,
) -> Result<(), (Hold, Duration)> {
    let not_loaded = Err((Hold::ModelNotLoaded, NOT_LOADED_RECHECK));
    let Some(r) = resident else {
        return not_loaded;
    };
    if !r.digest.as_deref().is_some_and(|d| model.digest_matches(d)) {
        return not_loaded;
    }
    if r.context_length.is_some_and(|c| c != u64::from(num_ctx)) {
        return not_loaded;
    }
    Ok(())
}

#[cfg(test)]
#[path = "idle_tests.rs"]
mod tests;
