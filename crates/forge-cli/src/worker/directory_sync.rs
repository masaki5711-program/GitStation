//! The worker task `directory_sync` (ADR-0021 amendment 2026-12-02): every
//! `auth.directory.interval_secs` (default 10 min) the people the PFS
//! portal's user management grants GitStation are read and linked or
//! created by the sign-in's rules
//! ([`forge_integ::portal_members::MembersSync::run_once`]), so the member
//! picker finds them before they ever sign in. Present only with
//! `auth.directory.enabled`.
//!
//! - A failed run writes no user; the next one waits [`RETRY_BASE`] × 2^n
//!   after the n-th failure in a row (1 min, 2 min, 4 min, …), at most the
//!   interval ([`Backoff`]). The failure is logged when a streak starts or
//!   changes and again at most every minute (`FG-AUTH-0032`, or the
//!   database's code), with the run's request id; the first success after
//!   a streak is logged (`forge.auth.directory_sync_recovered`).
//! - A run that wrote anything is logged (`forge.auth.directory_synced`,
//!   counts only). People the link rules refused are logged as one
//!   `FG-AUTH-0014` warn (`forge.auth.directory_skipped`, counts per
//!   reason) whenever those counts change — not every run.
//! - One worker at a time (the database's advisory lock): a run that finds
//!   it held is skipped with an info log (`forge.auth.directory_sync_busy`).
//!   A run never outlasts the interval (`FG-AUTH-0032 reason=deadline`).
//! - Every run's result goes to `forge.directory_sync_state` for
//!   `forge doctor` (line `auth.directory`); a failure to write it is
//!   logged once per streak and never stops the task. Names, e-mails,
//!   staff ids, subjects and tokens are never logged.

use std::time::Duration;

use forge_core::{telemetry, RequestId};
use forge_db::identities::directory::{self, Provisioned};
use forge_db::Db;
use forge_errors::{ErrorCode, ForgeError};
use forge_integ::portal_members::MembersSync;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::backoff::{Backoff, Next, Signature};

/// The backoff's base (30 s): the n-th failure in a row waits
/// `RETRY_BASE × 2^n`, at most the interval.
pub(crate) const RETRY_BASE: Duration = Duration::from_secs(30);

/// The task's state between runs.
#[derive(Debug)]
pub(crate) struct Lane {
    backoff: Backoff,
    interval: Duration,
    /// The skip counts last logged (`reason:count,…`); `None`: none yet.
    skips_logged: Option<String>,
    /// Writing the state row failed and was logged (until it works again).
    state_logged: bool,
}

/// What one [`Lane::step`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Stepped {
    /// Wait this long before the next run.
    pub(crate) delay: Duration,
    pub(crate) ok: bool,
    /// The failure was logged.
    pub(crate) logged: bool,
    /// The skip counts were logged (FG-AUTH-0014).
    pub(crate) skips_logged: bool,
    /// The run's counts (a success).
    pub(crate) done: Option<Provisioned>,
}

/// The failure's `reason` (for the state row).
fn reason_of(e: &ForgeError) -> String {
    e.context()
        .iter()
        .find(|(k, _)| *k == "reason")
        .map_or_else(|| "unknown".to_owned(), |(_, v)| v.clone()) // clone: stored
}

impl Lane {
    pub(crate) fn new(interval: Duration) -> Self {
        Self {
            backoff: Backoff::new(RETRY_BASE, interval.max(RETRY_BASE)),
            interval,
            skips_logged: None,
            state_logged: false,
        }
    }

    /// One run and its logging.
    pub(crate) async fn step(&mut self, db: &Db, sync: &MembersSync) -> Stepped {
        let request_id = RequestId::generate();
        let e = match sync.run_once(&request_id).await {
            Ok(Some(done)) => return self.succeeded(db, &request_id, done).await,
            Ok(None) => {
                tracing::info!(
                    target: "forge_cli",
                    event = "forge.auth.directory_sync_busy",
                    request_id = %request_id,
                    "another worker is syncing the portal's members; this run was skipped"
                );
                return Stepped {
                    delay: self.interval,
                    ok: true,
                    logged: false,
                    skips_logged: false,
                    done: None,
                };
            }
            Err(e) => e,
        };
        let decision = self.backoff.failure(Signature::of(&e), Instant::now());
        let recorded = directory::record_failure(db, e.code(), &reason_of(&e)).await;
        self.state_written(recorded, &request_id);
        if decision.log_failure {
            telemetry::log_failure(
                &e.with_context("task", "directory_sync")
                    .with_context("failures", decision.failures),
                &request_id,
            );
        }
        Stepped {
            delay: decision.delay,
            ok: false,
            logged: decision.log_failure,
            skips_logged: false,
            done: None,
        }
    }

    async fn succeeded(&mut self, db: &Db, request_id: &RequestId, done: Provisioned) -> Stepped {
        let decision = self.backoff.success(Next::AfterPeriod);
        if let Some(failures) = decision.recovered_after {
            tracing::info!(
                target: "forge_cli",
                event = "forge.auth.directory_sync_recovered",
                request_id = %request_id,
                failures,
                "the portal's members were read again"
            );
        }
        if done.touched() {
            tracing::info!(
                target: "forge_cli",
                event = "forge.auth.directory_synced",
                request_id = %request_id,
                members = done.members,
                created = done.created,
                linked = done.linked,
                renamed = done.renamed,
                skipped = done.skipped_total(),
                not_enabled = done.not_enabled,
                "the portal's members were provisioned"
            );
        }
        let skips = done.skipped_reasons();
        let changed = self.skips_logged.as_deref().unwrap_or("") != skips;
        let skips_logged = changed && !skips.is_empty();
        if skips_logged {
            telemetry::log_failure(
                &ForgeError::new(ErrorCode::IdentityLinkConflict)
                    .with_context("event", "forge.auth.directory_skipped")
                    .with_context("reason", "directory_skipped")
                    .with_context("task", "directory_sync")
                    .with_context("skipped", done.skipped_total())
                    .with_context("reasons", &skips),
                request_id,
            );
        }
        if changed {
            self.skips_logged = Some(skips);
        }
        let recorded = directory::record_success(db, &done).await;
        self.state_written(recorded, request_id);
        Stepped {
            delay: self.interval,
            ok: true,
            logged: false,
            skips_logged,
            done: Some(done),
        }
    }

    /// Log a failed state write once until one works again.
    fn state_written(&mut self, recorded: Result<(), ForgeError>, request_id: &RequestId) {
        match recorded {
            Ok(()) => self.state_logged = false,
            Err(e) => {
                if !self.state_logged {
                    self.state_logged = true;
                    telemetry::log_failure(
                        &e.with_context("task", "directory_sync_state"),
                        request_id,
                    );
                }
            }
        }
    }
}

/// Run the task until a stop is requested (the first run at once).
pub(crate) fn spawn(
    db: Db,
    sync: MembersSync,
    interval: Duration,
    mut stop: watch::Receiver<bool>,
) -> JoinHandle<()> {
    let mut lane = Lane::new(interval);
    tokio::spawn(async move {
        loop {
            if *stop.borrow() {
                return;
            }
            let stepped = lane.step(&db, &sync).await;
            tokio::select! {
                () = tokio::time::sleep(stepped.delay) => {}
                changed = stop.changed() => {
                    if changed.is_err() || *stop.borrow() {
                        return;
                    }
                }
            }
        }
    })
}

#[cfg(test)]
#[path = "directory_sync_tests.rs"]
mod tests;
