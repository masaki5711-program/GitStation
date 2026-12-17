//! `[llm.translate]`: the content translation (plan 23 §4.4, ADR-0043,
//! ADR-0039 Amendment 2026-12-03).
//!
//! | key | default | rule |
//! |---|---|---|
//! | `llm.translate.enabled` | `false` | the worker translates only when this and `llm.enabled` are `true` |
//! | `llm.translate.languages` | `ja,en,id` | the target languages, comma-separated, of `ja` / `en` / `id` |
//! | `llm.translate.chunk_chars` | 600 | 200 ..= 1 200: one call's input (≈ tokens; short calls keep the GPU free, plan 23 review) |
//! | `llm.translate.num_predict` | 800 | 64 ..= 1 600: one call's answer in tokens |
//! | `llm.translate.timeout_ms` | 25 000 | 5 000 ..= 60 000: one call (an in-flight call is also dropped when other work arrives) |
//! | `llm.translate.duty_day_percent` | 15 | 1 ..= 100: the GPU share by day |
//! | `llm.translate.duty_night_percent` | 50 | 1 ..= 100: by night |
//! | `llm.translate.daytime_without_gate` | `false` | `true` / `false`: when no Kanflow `ai-busy` gate is configured, `true` lets the translation run by day too (under `duty_day_percent` and every other hold); `false` keeps it to the night window (plan 23 Q5, ADR-0043 Amendment 2026-12-17) |
//! | `llm.translate.night_window` | `20:00-07:00` | `HH:MM-HH:MM` in `maintenance.window_time_zone` (may wrap midnight) |
//! | `llm.translate.quiet_after_secs` | 120 | 0 ..= 3 600: after another inference |
//! | `llm.translate.daily_gpu_seconds` | 7 200 | 0 ..= 86 400: the day's budget |
//! | `llm.translate.slowdown_factor` | `1.6` | a decimal 1.0 ..= 10.0 (text): slower than the baseline by this much is "someone else uses the GPU" |
//! | `llm.translate.backfill_days` | 30 | 0 ..= 365: merge requests updated within this many days (open ones always) |
//!
//! Every problem is `FG-SYS-0002` with `config_key` and `reason`.

use std::time::Duration;

use forge_errors::ForgeError;

use super::{invalid, unsigned};
use crate::llm::translate::Lang;

pub const ENABLED_KEY: &str = "llm.translate.enabled";
pub const LANGUAGES_KEY: &str = "llm.translate.languages";
pub const CHUNK_KEY: &str = "llm.translate.chunk_chars";
pub const NUM_PREDICT_KEY: &str = "llm.translate.num_predict";
pub const TIMEOUT_KEY: &str = "llm.translate.timeout_ms";
pub const DUTY_DAY_KEY: &str = "llm.translate.duty_day_percent";
pub const DUTY_NIGHT_KEY: &str = "llm.translate.duty_night_percent";
pub const DAYTIME_KEY: &str = "llm.translate.daytime_without_gate";
pub const NIGHT_KEY: &str = "llm.translate.night_window";
pub const QUIET_KEY: &str = "llm.translate.quiet_after_secs";
pub const BUDGET_KEY: &str = "llm.translate.daily_gpu_seconds";
pub const SLOWDOWN_KEY: &str = "llm.translate.slowdown_factor";
pub const BACKFILL_KEY: &str = "llm.translate.backfill_days";

/// `[llm.translate]` as loaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranslateConfig {
    pub enabled: bool,
    pub languages: Vec<Lang>,
    pub chunk_chars: u32,
    pub num_predict: u32,
    pub timeout: Duration,
    pub duty_day_percent: u32,
    pub duty_night_percent: u32,
    /// Run by day when no Kanflow gate is configured (an unreachable one still waits by day).
    pub daytime_without_gate: bool,
    /// Minutes after local midnight.
    pub night_start_min: u16,
    pub night_end_min: u16,
    pub quiet_after: Duration,
    pub daily_gpu: Duration,
    /// The slowdown factor in thousandths (1 600 = 1.6).
    pub slowdown_permille: u32,
    pub backfill_days: u32,
}

impl Default for TranslateConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            languages: Lang::ALL.to_vec(),
            chunk_chars: 600,
            num_predict: 800,
            timeout: Duration::from_millis(25_000),
            duty_day_percent: 15,
            duty_night_percent: 50,
            daytime_without_gate: false,
            night_start_min: 20 * 60,
            night_end_min: 7 * 60,
            quiet_after: Duration::from_secs(120),
            daily_gpu: Duration::from_secs(7_200),
            slowdown_permille: 1_600,
            backfill_days: 30,
        }
    }
}

fn ranged<'a>(
    get: &impl Fn(&str) -> Option<&'a str>,
    key: &'static str,
    default: u32,
    (min, max): (u32, u32),
) -> Result<u32, ForgeError> {
    let n = unsigned(get, key, default)?;
    if n < min {
        return Err(invalid(key, "below_min"));
    }
    if n > max {
        return Err(invalid(key, "above_max"));
    }
    Ok(n)
}

fn text<'a>(
    get: &impl Fn(&str) -> Option<&'a str>,
    key: &'static str,
) -> Result<Option<&'a str>, ForgeError> {
    match get(key).map(str::trim) {
        Some("") => Err(invalid(key, "empty")),
        other => Ok(other),
    }
}

/// `true` / `false` (absent: `false`).
fn flag<'a>(get: &impl Fn(&str) -> Option<&'a str>, key: &'static str) -> Result<bool, ForgeError> {
    match text(get, key)? {
        None | Some("false") => Ok(false),
        Some("true") => Ok(true),
        Some(_) => Err(invalid(key, "invalid")),
    }
}

/// `HH:MM` → minutes after midnight.
fn clock(s: &str) -> Option<u16> {
    let (h, m) = s.trim().split_once(':')?;
    if h.len() != 2 || m.len() != 2 {
        return None;
    }
    let h: u16 = h.parse().ok()?;
    let m: u16 = m.parse().ok()?;
    (h < 24 && m < 60).then_some(h * 60 + m)
}

/// `1.6` → 1 600 (at most three decimals).
fn permille(s: &str) -> Option<u32> {
    let (whole, frac) = s.trim().split_once('.').unwrap_or((s.trim(), ""));
    if whole.is_empty() || frac.len() > 3 || !frac.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let whole: u32 = whole.parse().ok()?;
    let frac_value: u32 = if frac.is_empty() {
        0
    } else {
        format!("{frac:0<3}").parse().ok()?
    };
    whole.checked_mul(1_000)?.checked_add(frac_value)
}

impl TranslateConfig {
    pub(super) fn load<'a>(get: &impl Fn(&str) -> Option<&'a str>) -> Result<Self, ForgeError> {
        let d = Self::default();
        let enabled = flag(get, ENABLED_KEY)?;
        let daytime_without_gate = flag(get, DAYTIME_KEY)?;
        let languages = match text(get, LANGUAGES_KEY)? {
            None => d.languages.clone(), // clone: the default list
            Some(list) => {
                let mut out = Vec::new();
                for l in list.split(',').map(str::trim) {
                    let lang = Lang::parse(l).ok_or_else(|| invalid(LANGUAGES_KEY, "invalid"))?;
                    if !out.contains(&lang) {
                        out.push(lang);
                    }
                }
                out
            }
        };
        let (night_start_min, night_end_min) = match text(get, NIGHT_KEY)? {
            None => (d.night_start_min, d.night_end_min),
            Some(w) => {
                let (a, b) = w
                    .split_once('-')
                    .ok_or_else(|| invalid(NIGHT_KEY, "invalid"))?;
                match (clock(a), clock(b)) {
                    (Some(a), Some(b)) if a != b => (a, b),
                    _ => return Err(invalid(NIGHT_KEY, "invalid")),
                }
            }
        };
        let slowdown_permille = match text(get, SLOWDOWN_KEY)? {
            None => d.slowdown_permille,
            Some(s) => match permille(s) {
                Some(p) if (1_000..=10_000).contains(&p) => p,
                Some(_) => return Err(invalid(SLOWDOWN_KEY, "out_of_range")),
                None => return Err(invalid(SLOWDOWN_KEY, "invalid")),
            },
        };
        Ok(Self {
            enabled,
            languages,
            chunk_chars: ranged(get, CHUNK_KEY, d.chunk_chars, (200, 1_200))?,
            num_predict: ranged(get, NUM_PREDICT_KEY, d.num_predict, (64, 1_600))?,
            timeout: Duration::from_millis(u64::from(ranged(
                get,
                TIMEOUT_KEY,
                25_000,
                (5_000, 60_000),
            )?)),
            duty_day_percent: ranged(get, DUTY_DAY_KEY, d.duty_day_percent, (1, 100))?,
            duty_night_percent: ranged(get, DUTY_NIGHT_KEY, d.duty_night_percent, (1, 100))?,
            daytime_without_gate,
            night_start_min,
            night_end_min,
            quiet_after: Duration::from_secs(u64::from(ranged(get, QUIET_KEY, 120, (0, 3_600))?)),
            daily_gpu: Duration::from_secs(u64::from(ranged(get, BUDGET_KEY, 7_200, (0, 86_400))?)),
            slowdown_permille,
            backfill_days: ranged(get, BACKFILL_KEY, d.backfill_days, (0, 365))?,
        })
    }

    /// The slowdown factor as a number (1.6).
    pub fn slowdown_factor(&self) -> f64 {
        f64::from(self.slowdown_permille) / 1_000.0
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn load(pairs: &[(&str, &str)]) -> Result<TranslateConfig, ForgeError> {
        let map: BTreeMap<&str, &str> = pairs.iter().copied().collect();
        TranslateConfig::load(&|k| map.get(k).copied())
    }

    #[test]
    fn translation_is_off_by_default_with_the_planned_bounds() {
        let cfg = load(&[]).expect("defaults");
        assert_eq!(cfg, TranslateConfig::default());
        assert!(!cfg.enabled);
        assert_eq!(cfg.languages, vec![Lang::Ja, Lang::En, Lang::Id]);
        assert_eq!((cfg.duty_day_percent, cfg.duty_night_percent), (15, 50));
        assert_eq!((cfg.night_start_min, cfg.night_end_min), (1200, 420));
        assert!((cfg.slowdown_factor() - 1.6).abs() < 1e-9);
        assert!(!cfg.daytime_without_gate);
    }

    #[test]
    fn daytime_without_gate_is_a_checked_flag() {
        assert!(
            load(&[(DAYTIME_KEY, "true")])
                .expect("true")
                .daytime_without_gate
        );
        assert!(
            !load(&[(DAYTIME_KEY, "false")])
                .expect("false")
                .daytime_without_gate
        );
        for bad in ["yes", "1", ""] {
            let e = load(&[(DAYTIME_KEY, bad)]).expect_err(bad);
            assert_eq!(e.code(), forge_errors::ErrorCode::ConfigInvalid, "{bad}");
            assert!(e.to_string().contains(DAYTIME_KEY), "{bad}: {e}");
        }
    }

    #[test]
    fn values_are_checked() {
        let cfg = load(&[
            (ENABLED_KEY, "true"),
            (LANGUAGES_KEY, "en, ja"),
            (NIGHT_KEY, "22:30-06:00"),
            (SLOWDOWN_KEY, "2.25"),
            (BUDGET_KEY, "3600"),
        ])
        .expect("valid");
        assert!(cfg.enabled);
        assert_eq!(cfg.languages, vec![Lang::En, Lang::Ja]);
        assert_eq!(
            (cfg.night_start_min, cfg.night_end_min),
            (22 * 60 + 30, 360)
        );
        assert_eq!(cfg.slowdown_permille, 2_250);
        assert_eq!(cfg.daily_gpu, Duration::from_secs(3600));
        for (key, bad) in [
            (LANGUAGES_KEY, "fr"),
            (NIGHT_KEY, "25:00-07:00"),
            (NIGHT_KEY, "20:00"),
            (NIGHT_KEY, "07:00-07:00"),
            (SLOWDOWN_KEY, "0.5"),
            (SLOWDOWN_KEY, "fast"),
            (CHUNK_KEY, "5000"),
            (NUM_PREDICT_KEY, "4000"),
            (TIMEOUT_KEY, "600000"),
            (DUTY_DAY_KEY, "0"),
            (ENABLED_KEY, "yes"),
        ] {
            let e = load(&[(key, bad)]).expect_err(bad);
            assert!(e.to_string().contains(key), "{key}={bad}: {e}");
        }
    }
}
