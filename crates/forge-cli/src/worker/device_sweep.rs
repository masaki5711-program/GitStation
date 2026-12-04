//! The `device_sweep` task of `forge worker` (plan 24, ADR-0044 §5): every
//! [`PERIOD`] it retires the device tokens replaced by a rotation whose
//! replacement was never used within 24 hours (`revoked_reason = 'rotated'`,
//! forge-db `devices::sweep_replaced`) and marks the pending or approved
//! device authorizations past their time as expired (forge-db
//! `devices::sweep_expired_authorizations`), at most
//! [`SWEEP_BATCH`] rows each, as `system`. Each row is its own short change
//! under its row lock, so two workers never handle one row twice.
//!
//! A row that fails is logged here once per run with its `error_code`
//! (`forge.worker.device_sweep_row_failed`) and the run goes on with the
//! next row; the run's summary counts the failures. A run with a failed
//! row waits for the period (no hot loop on a row that keeps failing). A
//! failure to list the rows (the database: `FG-DB-0001` / `FG-DB-0002`) is
//! returned and logged once per failure streak by the supervisor with
//! `error_code` and `task=device_sweep`, then retried after the backoff.

use std::time::Duration;

use forge_core::RequestId;
use forge_db::change::{Actor, ChangeContext};
use forge_db::devices::{sweep_expired_authorizations, sweep_replaced, Swept, SWEEP_BATCH};
use forge_db::Db;
use forge_errors::ForgeError;

use super::supervise::Next;

/// The task's name in the supervisor's logs.
pub(crate) const NAME: &str = "device_sweep";
/// How often a run starts when nothing is left.
pub(crate) const PERIOD: Duration = Duration::from_secs(60);
/// The audit label of the worker's changes.
const ACTOR_LABEL: &str = "forge-worker";

/// One run: one batch of each sweep; a full batch without a failure asks to
/// run again at once.
pub(crate) async fn run_device_sweep(db: &Db) -> Result<Next, ForgeError> {
    let request_id = RequestId::generate();
    let mut ctx = ChangeContext::new(Actor::System, request_id.clone()); // clone: logged below
    ctx.actor_label = Some(ACTOR_LABEL.to_owned());
    let replaced = sweep_replaced(db, &ctx, SWEEP_BATCH).await?;
    report(&request_id, "replaced_token", &replaced);
    let expired = sweep_expired_authorizations(db, &ctx, SWEEP_BATCH).await?;
    report(&request_id, "device_authorization", &expired);
    let failed = replaced.failed.len() + expired.failed.len();
    if replaced.done > 0 || expired.done > 0 || failed > 0 {
        tracing::info!(
            target: "forge_cli",
            task = NAME,
            request_id = %request_id,
            retired = replaced.done,
            expired = expired.done,
            failed,
            "forge.worker.device_sweep"
        );
    }
    let full = |s: &Swept| s.done >= SWEEP_BATCH.unsigned_abs();
    if failed == 0 && (full(&replaced) || full(&expired)) {
        return Ok(Next::Immediately);
    }
    Ok(Next::AfterPeriod)
}

/// Log each failed row once, with its code (the run goes on).
fn report(request_id: &RequestId, row_kind: &'static str, swept: &Swept) {
    for (id, e) in &swept.failed {
        tracing::error!(
            target: "forge_cli",
            task = NAME,
            request_id = %request_id,
            error_code = e.code().id(),
            row_kind,
            row_id = *id,
            error = %e,
            "forge.worker.device_sweep_row_failed"
        );
    }
}

#[cfg(test)]
mod tests {
    use forge_db::test_support::FreshDb;

    use super::*;

    /// A run on a database with nothing to sweep waits for the period.
    #[tokio::test]
    async fn a_device_sweep_with_nothing_due_waits_for_the_period() {
        let t = FreshDb::migrated().await;
        assert_eq!(
            run_device_sweep(&t.db).await.expect("run"),
            Next::AfterPeriod
        );
        t.drop_now().await;
    }
}
