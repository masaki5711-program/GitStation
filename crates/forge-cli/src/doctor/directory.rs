//! `forge doctor` for the PFS portal's members, pre-provisioned
//! (ADR-0021 amendment 2026-12-02; runbook oidc-login
//! 「ポータルの利用者の事前登録」):
//!
//! - `auth.directory` (database): skipped while `auth.directory.enabled`
//!   is off; never synced (`reason=never_synced`) or no success within
//!   three intervals (`reason=stale`, with the last error) is
//!   `FG-AUTH-0032`; a success with failures since is a warning naming the
//!   last error; otherwise the counts and the age of the last success.

use forge_core::config::Config;
use forge_db::identities::directory::DirectoryHealth;
use forge_db::Db;
use forge_errors::{ErrorCode, ForgeError};

use super::{fail, ok, skip, warn, Check};

pub(super) const NAME: &str = "auth.directory";

/// `auth.directory`.
pub(super) async fn directory_check(db: &Db, cfg: &Config) -> Check {
    if !cfg.auth.directory.enabled {
        return skip(
            NAME,
            "auth.directory.enabled is off: people appear after their first sign-in",
        );
    }
    match forge_db::identities::directory::health(db).await {
        Ok(h) => directory_line(h.as_ref(), cfg.auth.directory.interval.as_secs()),
        Err(e) => fail(NAME, e),
    }
}

fn directory_line(h: Option<&DirectoryHealth>, interval_secs: u64) -> Check {
    let max = i64::try_from(interval_secs.saturating_mul(3)).unwrap_or(i64::MAX);
    let failed = |reason: &'static str| {
        let mut e = ForgeError::new(ErrorCode::DirectorySyncFailed)
            .with_context("reason", reason)
            .with_context("max_age_secs", max);
        if let Some(h) = h {
            e = e.with_context("failures", h.failures);
            if let Some(code) = &h.last_error_code {
                e = e.with_context("last_error_code", code);
            }
            if let Some(last) = &h.last_reason {
                e = e.with_context("last_reason", last);
            }
            if let Some(age) = h.success_age_secs {
                e = e.with_context("age_secs", age);
            }
        }
        fail(NAME, e)
    };
    let Some(h) = h else {
        return failed("never_synced");
    };
    let Some(age) = h.success_age_secs else {
        return failed("never_synced");
    };
    if age > max {
        return failed("stale");
    }
    let counts = format!(
        "{} member(s), {} skipped, {} switched off; last success {age} s ago",
        h.members, h.skipped, h.not_enabled
    );
    if h.failures > 0 {
        return warn(
            NAME,
            &format!(
                "{counts}; {} failed run(s) since ({} {})",
                h.failures,
                h.last_error_code.as_deref().unwrap_or("?"),
                h.last_reason.as_deref().unwrap_or("?")
            ),
        );
    }
    ok(NAME, &counts)
}

#[cfg(test)]
mod tests {
    use super::super::Outcome;
    use super::*;

    fn health(age: Option<i64>, failures: i32) -> DirectoryHealth {
        DirectoryHealth {
            success_age_secs: age,
            failures,
            last_error_code: (failures > 0).then(|| "FG-AUTH-0032".to_owned()),
            last_reason: (failures > 0).then(|| "timeout".to_owned()),
            members: 40,
            skipped: 2,
            not_enabled: 1,
        }
    }

    #[test]
    fn the_directory_line_names_the_age_and_the_last_error() {
        let Outcome::Ok(text) = directory_line(Some(&health(Some(30), 0)), 600).outcome else {
            panic!("a fresh sync is ok");
        };
        assert!(text.contains("40 member(s)"), "{text}");
        let Outcome::Warn(text) = directory_line(Some(&health(Some(900), 2)), 600).outcome else {
            panic!("failures since a recent success warn");
        };
        assert!(text.contains("FG-AUTH-0032 timeout"), "{text}");
        for (h, reason) in [
            (Some(health(Some(1801), 3)), "reason=stale"),
            (Some(health(None, 1)), "reason=never_synced"),
            (None, "reason=never_synced"),
        ] {
            let Outcome::Fail(e) = directory_line(h.as_ref(), 600).outcome else {
                panic!("{reason} fails");
            };
            assert_eq!(e.code(), ErrorCode::DirectorySyncFailed);
            assert!(e.to_string().contains(reason), "{e}");
        }
    }
}
