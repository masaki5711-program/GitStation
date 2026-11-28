//! The job tasks of `forge worker` (ADR-0016 §7): the job runner (claims
//! a job for the kinds with a registered handler, at once again after a
//! job) and the reaper (every 30 s, also once at startup so leases left by
//! a crashed worker are ended early).
//!
//! **Idle** (plan 18 S2): a run that found nothing waits for a wake of the
//! process's hub — `NOTIFY forge_jobs, <kind>` from the statement that
//! made a job claimable — or the due time of the next scheduled job, and
//! looks by itself every `jobs.safety_poll_ms` (10 s) at the latest, every
//! second while the LISTEN connection is down
//! (`forge_db::jobs::JobRunner::wait_for_work`). The wake is a hint: the
//! claim reads the queue. On a `Db` without a hub the run sleeps
//! [`JOB_POLL_PERIOD`] instead, as before plan 18.
//!
//! **Slots** (merge load test 2026-11-17, F2): the runner runs in
//! `review.worker_job_concurrency` slots (default 4) — one supervised task
//! each, sharing one `JobRunner`. The claim order is forge-db's priority
//! (the merge queue's train pipeline, versions and queued merge requests'
//! checks before a target push's fan-out and the conflict scans). Each
//! kind has a cap ([`KIND_CAPS`], 1 for a kind not listed), so a slow kind
//! never takes every slot; and two jobs with the same ordering key never
//! run at once (forge-db `jobs::ordering_key`): one merge request's
//! versions (`merge_request.refresh` must not record an older head after a
//! newer one), checks and scans, one merge request's spec index, one
//! head's risk and drift runs. The other kinds (provision, schedules,
//! spec publish, relink) keep cap 1: one at a time, as before. Every run
//! holds at most a few write-pool connections at a time, hence the bound
//! of half the write pool.
//!
//! **Prepare lane** (merge load test 2026-11-28 §7, ADR-0037 Amendment
//! 2026-11-28): `review.worker_prepare_slots` (default 1) more tasks run
//! only `merge_request.prepare` (forge-db `JobRunner::reserve`): beside
//! prepare's cap in the general slots, sharing the ordering keys, woken on
//! their own subscription ([`run_reserved_job`]). However many
//! mergeability checks the landings fan out, a new merge request's prepare
//! job never waits for one of them to end.
//!
//! Handlers are registered in [`handlers`]: `repository.provision` (step
//! D4 MR3b, `provision`), `merge_request.refresh` (M3 R1b, `review`),
//! `merge_request.mergeability` (M3 R2, `review`),
//! `merge_request.conflict_scan` (M3 X6, `review`) and `check.spec_drift`
//! (M3 X2, `spec_drift`) and `check.risk` (M3 X7, `risk`). The audit seal is a task (`seal`), not a job.
//!
//! Shutdown: a job may run for up to its timeout (≤ 1 h), longer than a
//! stop should wait. A job in progress gets [`SHUTDOWN_GRACE`]; then its
//! handler is aborted and, once it has ended, the job is handed back
//! (`queued`, ready now, the attempt not counted — a shutdown is not the
//! job's fault; `FG-DB-0007 reason=released_on_shutdown`). See
//! `forge_db::jobs::JobRunner::run_once_until`.
//!
//! Worst case a stop waits for the job runner: [`SHUTDOWN_GRACE`] (10 s) +
//! the abort wait (`forge_db::jobs::ABORT_WAIT`, 5 s) + the hand-back
//! (`forge_db::jobs::RELEASE_TIMEOUT`, 5 s) ≈ 20 s. A handler that does not
//! end after the abort keeps its job leased (`left_leased`) instead of
//! being released, so it can never overlap the next attempt.

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use forge_db::jobs::{JobHandler, JobKind, JobRunner, Ran, REAP_BATCH};
use forge_db::Db;
use forge_errors::ForgeError;
use tokio::sync::watch;

use super::ci_schedules::ScheduleFireHandler;
use super::pipelines::PipelineHandler;
use super::prepare::PrepareHandler;
use super::provision::{ProvisionHandler, Storage};
use super::review::{ConflictScanHandler, MergeabilityHandler, RefreshHandler};
use super::risk::RiskHandler;
use super::search_documents::SearchDocumentsHandler;
use super::spec_drift::SpecDriftHandler;
use super::spec_index::SpecIndexHandler;
use super::spec_publish::SpecPublishHandler;
use super::supervise::Next;
use super::work_items::RelinkHandler;

/// How often an idle runner without a wake hub looks for a ready job; also
/// the base of a failing runner's backoff.
pub(crate) const JOB_POLL_PERIOD: Duration = Duration::from_secs(1);
/// How often expired leases are reaped (ADR-0016 §7).
pub(crate) const REAP_PERIOD: Duration = Duration::from_secs(30);
/// How long a job in progress may finish after a shutdown request.
pub(crate) const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);

/// The most jobs of a kind running at once in one worker (a kind not
/// listed: 1). The conflict scan is the slow one (seconds of git per run).
pub(crate) const KIND_CAPS: &[(&str, usize)] = &[
    (forge_db::review::REFRESH_JOB, 2),
    // Plan 18 S6: a version's refresh, check, risk and spec runs in one.
    (forge_db::review::PREPARE_JOB, 3),
    (forge_db::review::MERGEABILITY_JOB, 3),
    (forge_db::review::CONFLICT_SCAN_JOB, 1),
    (forge_db::pipelines::PIPELINE_CREATE_JOB, 2),
    (forge_db::checks::risk::RISK_JOB, 2),
    (forge_db::checks::spec_drift::SPEC_DRIFT_JOB, 2),
    (forge_db::checks::spec_index::SPEC_INDEX_JOB, 2),
];

/// The cap of `kind` ([`KIND_CAPS`]).
pub(crate) fn kind_cap(kind: &JobKind) -> NonZeroUsize {
    KIND_CAPS
        .iter()
        .find(|(k, _)| *k == kind.as_str())
        .and_then(|(_, cap)| NonZeroUsize::new(*cap))
        .unwrap_or(NonZeroUsize::MIN)
}

/// The kinds the prepare lane's slots run (`review.worker_prepare_slots`).
pub(crate) const PREPARE_LANE: &[&str] = &[forge_db::review::PREPARE_JOB];

/// The main job runner: every handler of [`handlers`], each kind under
/// its cap ([`kind_cap`]). It claims exactly the registered kinds, each in
/// forge-db's priority tiers (a kind not named there is the default tier).
/// With `prepare_slots` above zero it reserves the [`PREPARE_LANE`] for
/// those slots (module docs).
pub(crate) fn main_runner(
    db: &Db,
    storage: &Storage,
    prepare_slots: u32,
) -> Result<JobRunner, ForgeError> {
    let mut runner = JobRunner::new(db.clone(), forge_db::jobs::WorkerId::generate()); // clone: pool handles
    for handler in handlers(db, storage)? {
        // Merge load test 2026-11-17 (F2): each kind under its cap.
        runner.limit_kind(&handler.kind(), kind_cap(&handler.kind()));
        runner.register(handler)?;
    }
    if prepare_slots > 0 {
        let lane = PREPARE_LANE
            .iter()
            .map(|k| {
                JobKind::parse(k).ok_or_else(|| {
                    ForgeError::new(forge_errors::ErrorCode::Internal)
                        .with_context("operation", "worker.prepare_lane")
                        .with_context("reason", "invalid_job_kind")
                        .with_context("kind", *k)
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        runner.reserve(&lane)?;
    }
    Ok(runner)
}

/// Every job handler of this build: `repository.provision` (D4 MR3b),
/// `merge_request.refresh` (M3 R1b: merge request versions),
/// `merge_request.mergeability` (M3 R2: the trial merge),
/// `merge_request.conflict_scan` (M3 X6: conflicts between merge requests),
/// `check.spec_drift` (M3 X2: `forge/spec-drift`), `check.risk` (M3 X7:
/// `forge/risk`) and `check.spec_index` (M3 X4: `forge/spec-lint` and
/// `forge/spec-trace`; plan 13 stage 2: `forge/doc-lint`; plan 14 C1:
/// `forge/ci-lint`) and `work_items.relink` (ADR-0016 Amendment
/// 2026-11-12: work items of existing merge requests after a binding) and
/// `search.index_documents` (plan 20 K4: documents into the search).
pub(crate) fn handlers(db: &Db, storage: &Storage) -> Result<Vec<Arc<dyn JobHandler>>, ForgeError> {
    // clone: the handler owns its storage handles (paths and an Arc)
    let provision = ProvisionHandler::new(db, storage.clone())?;
    let refresh = RefreshHandler::new(db, storage)?;
    // Plan 18 S6: `merge_request.prepare` (a version and its checks in one
    // job; the version job stays for jobs enqueued before it).
    let prepare = PrepareHandler::new(db, storage)?;
    let mergeability = MergeabilityHandler::new(db, storage)?;
    let conflicts = ConflictScanHandler::new(db, storage)?;
    let spec_drift = SpecDriftHandler::new(db, storage)?;
    let risk = RiskHandler::new(db, storage)?;
    let spec_index = SpecIndexHandler::new(db, storage)?;
    // M4 C2: `ci.pipeline_create` (CI pipelines from pushes and versions).
    let pipelines = PipelineHandler::new(db, storage)?;
    // M4 C12: `ci.schedule_fire` (one due time of a pipeline schedule).
    let schedules = ScheduleFireHandler::new(db, storage)?;
    // M4 C12: `spec.publish` (plan 04 §6: a version tag publishes a spec).
    let spec_publish = SpecPublishHandler::new(db, storage)?;
    // ADR-0016 Amendment 2026-11-12: detect merge requests again after a binding.
    let relink = RelinkHandler::new(db)?;
    // Plan 20 K4: `search.index_documents` (the default branch's documents).
    let search_documents = SearchDocumentsHandler::new(db, storage)?;
    Ok(vec![
        Arc::new(provision),
        Arc::new(refresh),
        Arc::new(prepare),
        Arc::new(mergeability),
        Arc::new(conflicts),
        Arc::new(spec_drift),
        Arc::new(risk),
        Arc::new(spec_index),
        Arc::new(pipelines),
        Arc::new(schedules),
        Arc::new(spec_publish),
        Arc::new(relink),
        Arc::new(search_documents),
    ])
}

/// One run of the job runner: one job (or none); a shutdown request gives
/// the job in progress `grace`, then releases it. A run that found nothing
/// waits for work before it returns (module docs), until a stop is
/// requested.
pub(crate) async fn run_job(
    jobs: &JobRunner,
    grace: Duration,
    mut shutdown: watch::Receiver<bool>,
) -> Result<Next, ForgeError> {
    let mut idle = shutdown.clone(); // clone: the idle wait watches the signal too
    let stop = async move {
        // The watch guard is dropped inside this statement, never held
        // across an await. A closed channel without a request never stops
        // the run (the task loop reports the channel).
        let closed = shutdown.wait_for(|stop| *stop).await.is_err();
        if closed {
            std::future::pending::<()>().await;
        }
    };
    Ok(match jobs.run_once_until(stop, grace).await? {
        // A job ran: more may be ready, look again at once.
        Some(
            Ran::Succeeded(_)
            | Ran::Retrying { .. }
            | Ran::Dead { .. }
            | Ran::Fenced(_)
            | Ran::Released { .. }
            | Ran::LeftLeased { .. }
            | Ran::Unrecorded { .. },
        ) => Next::Immediately,
        None if jobs.waits_on_wake() => {
            // Stopped or not: the task loop looks at the signal (and
            // reports a closed channel) before the next run.
            wait_for_work(jobs, &mut idle).await?;
            Next::Waited
        }
        None => Next::AfterPeriod,
    })
}

/// One run of a prepare-lane slot (`review.worker_prepare_slots`): a job
/// of the reserved kinds only, as [`run_job`] (the same shutdown grace and
/// hand-back), waiting on the lane's own subscription when idle.
pub(crate) async fn run_reserved_job(
    jobs: &JobRunner,
    grace: Duration,
    mut shutdown: watch::Receiver<bool>,
) -> Result<Next, ForgeError> {
    let mut idle = shutdown.clone(); // clone: the idle wait watches the signal too
    let stop = async move {
        // As in `run_job`: the guard is dropped inside this statement.
        let closed = shutdown.wait_for(|stop| *stop).await.is_err();
        if closed {
            std::future::pending::<()>().await;
        }
    };
    if jobs.reserved_kinds().is_empty() {
        // No lane (`run_all` starts none then): never spin.
        return Ok(Next::AfterPeriod);
    }
    Ok(match jobs.run_reserved_once_until(stop, grace).await? {
        Some(
            Ran::Succeeded(_)
            | Ran::Retrying { .. }
            | Ran::Dead { .. }
            | Ran::Fenced(_)
            | Ran::Released { .. }
            | Ran::LeftLeased { .. }
            | Ran::Unrecorded { .. },
        ) => Next::Immediately,
        None if jobs.waits_on_wake() => {
            tokio::select! {
                waited = jobs.wait_for_reserved_work() => waited?,
                // The watch guard is dropped with this arm, before any await.
                _ = idle.wait_for(|stop| *stop) => {}
            }
            Next::Waited
        }
        None => Next::AfterPeriod,
    })
}

/// The idle wait of a runner on the wake hub
/// (`forge_db::jobs::JobRunner::wait_for_work`). `Ok(false)`: ended early
/// by a stop request or a closed stop channel — the caller must not look
/// again without checking it. `Err`: the next due time could not be read
/// (the caller backs off).
pub(crate) async fn wait_for_work(
    jobs: &JobRunner,
    stop: &mut watch::Receiver<bool>,
) -> Result<bool, ForgeError> {
    tokio::select! {
        waited = jobs.wait_for_work() => waited.map(|()| true),
        // The watch guard is dropped with this arm, before any await.
        _ = stop.wait_for(|stop| *stop) => Ok(false),
    }
}

/// One run of the reaper (it logs every expired lease itself).
pub(crate) async fn reap(jobs: &JobRunner) -> Result<Next, ForgeError> {
    let reported = jobs.reap_and_report().await?;
    let full = i64::try_from(reported.len()).unwrap_or(i64::MAX) >= REAP_BATCH;
    Ok(if full {
        Next::Immediately
    } else {
        Next::AfterPeriod
    })
}
