//! `forge worker` — the background tasks of ADR-0016 §7, until SIGINT /
//! SIGTERM. Each [`Task`] runs in its own loop (`supervise`): one run, then
//! a wait (its period, none when the run asked to go on at once, or the
//! backoff after a failure). A failed run is logged and retried. Shutdown is
//! noticed while waiting, so a run in progress (bounded by its own timeout)
//! finishes first; only a panic or a lost shutdown channel aborts the other
//! tasks mid-run, so every run must be cancel-safe (see `supervise::Runner`).
//! Failure logging and backoff: `backoff`.
//!
//! Tasks today: the outbox sequencer (every 200 ms, at once again after a
//! full batch so a backlog drains without a pause), the job runner and the
//! job reaper (`jobs`: the runner is the one task that reacts to shutdown
//! mid-run, after a grace), and the audit seal (`seal`: looks every 10 s,
//! seals a minute after the last seal or when more than 1000 rows wait)
//! and, when any subscriber is registered, the event subscribers
//! (`subscribers`, C5: woken by the sequencer's NOTIFY or the 5 s poll),
//! and the purge of projects whose grace period is over (`purge`, D5 MR4:
//! every `hosting.purge_interval_secs`, at once again after a full batch),
//! and the purge of web sessions 30 days past their end (`session_purge`,
//! M2 MR6: every `web.session_purge_interval_secs`, at once again after a
//! full batch), and the mergeability sweep (`mergeability_sweep`, M3 R2:
//! every 30 s, stale `checking` rows ended and deferred `unchecked` rows
//! re-requested), and the record of expired CODEOWNERS suspensions
//! (`codeowners_restore`, M3 R6: every 60 s), and the check-run
//! retention (`check_run_retention`: every hour, check runs past
//! `review.check_run_retention_days`), and the spec drift sweep
//! (`spec_drift_sweep`, M3 X2: every 60 s, `error` for dead
//! `check.spec_drift` jobs left without a run), and the risk sweep
//! (`risk_sweep`, M3 X7: the same for `check.risk`), the spec index sweep
//! (`spec_index_sweep`, M3 X4: every 60 s, `error` for the four runs of dead
//! `check.spec_index` jobs), the rejection of expired act-as
//! assertions (`act_as_sweep`, M3 S2: every 60 s), the PC connection sweep
//! (`device_sweep`, plan 24: replaced device tokens retired after 24 h and
//! stale device authorizations expired, every 60 s), and the repository
//! maintenance (`maintenance`, M3 O3: its OWN job runner for
//! `repository.maintain` — the main runner never claims it, so a long gc
//! never delays another job — and the nightly schedule, every 60 s), and
//! the webhook lane (`webhooks`, M3 I2: its OWN job runner for
//! `webhook.deliver` with the `webhook-dispatch` subscriber, only with
//! `webhook.secret_keys_file`) and the delivery history's retention
//! (`webhook_delivery_retention`, every hour), and the in-app
//! notifications' retention (`in_app_notification_retention`, M3 U4: every
//! hour, read items after 30 days, every item after 180).
//!
//! Before the first run the seal keys are read (`audit.seal_keys_file` is
//! required: without it the worker does not start, `FG-SYS-0002
//! reason=missing`), the storage root is opened (`storage.root` is required
//! too: the `repository.provision` job creates repositories there, D4 MR3b;
//! `FG-SYS-0002` / `FG-REPO-0001` before anything runs), the database is
//! connected and the schema checked (ADR-0014): the worker never migrates.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use forge_core::config::{Config, MaintenanceConfig, MirrorConfig, ReviewConfig, SealKeys};
use forge_db::jobs::JobRunner;
use forge_db::sequencer::{self, Assigned, AuditSequencing, BatchSize, SeqRange};
use forge_db::subscribers::Registry;
use forge_db::{Db, MIGRATOR};
use forge_errors::{ErrorCode, ForgeError};
#[cfg(test)]
use forge_notify::Sender;
use tokio::sync::watch;

use crate::runtime::block_on;

mod backoff;
pub(crate) mod jobs;
// ── D4 MR3b: repository provisioning ──
pub(crate) mod provision;
// ── end D4 MR3b ──
// ── D5 MR4: the purge ──
pub(crate) mod purge;
// ── end D5 MR4 ──
// ── M3 R1b: merge request versions ──
mod review;
// ── end M3 R1b ──
// ── M3 X2: `forge/spec-drift` (the `check.spec_drift` job) ──
mod spec_drift;
mod spec_drift_sweep;
// ── M3 X4: `forge/spec-lint` and `forge/spec-trace` (the `check.spec_index` job) ──
mod spec_index;
mod spec_index_sweep;
// ── end M3 X2 ──
// ── M4 C2: CI pipelines (the `ci.pipeline_create` job) ──
mod pipelines;
mod prepare;
mod prepare_sweep;
// ── M3 X7: `forge/risk` (the `check.risk` job) ──
mod risk;
mod risk_sweep;
// ── end M3 X7 ──
// ── M3 R2: stale and deferred mergeability checks ──
mod mergeability_sweep;
// ── end M3 R2 ──
// ── M3 R6: expired CODEOWNERS suspensions ──
mod codeowners_restore;
// ── end M3 R6 ──
// ── M3 O3: the repository maintenance (own runner + schedule) ──
pub(crate) mod maintenance;
// ── M3 O2: the push mirror lane ──
pub(crate) mod mirror;
// ── end M3 O2 ──
// ── end M3 O3 ──
// ── M3 N1: the notification lane (the subscriber and its own job runner) ──
mod notify_lane;
// ADR-0036: the portal news lane.
mod portal_news;
// ADR-0038 §1: the copy of the PFS org master.
mod org_master;
// ADR-0021 amendment 2026-12-02: the PFS portal's members, pre-provisioned.
mod directory_sync;
// Plan 19 L5-3: the local LLM gateway and its records' upkeep.
mod llm;
// Plan 19 L5-5: the merge request first pass with the gateway.
mod ai_review;
// Plan 22 stage 1: the auto-merge AI risk layer (shadow).
mod merge_risk;
// Plan 23: the content translation (the `Idle` tier).
mod translate;
// Plan 19 L5-8: approval summaries with the gateway.
mod agent_recommend;
mod approval_summary;
mod asset_draft;
// ── end M3 N1 ──
mod seal;
// Plan 20 K4: the `search.index_documents` job.
mod search_documents;
// ── M3 I1c: events retention ──
mod events_retention;
// ── end M3 I1c ──
// ── check run retention (feat/db-check-run-retention) ──
mod act_as_sweep;
// Plan 24 (ADR-0044): replaced device tokens and stale authorizations.
mod device_sweep;
// M4 C3: the CI lease reaper and the no-runner alert.
mod check_run_retention;
mod ci_leases;
// M4 C5: the ci/pipeline check and the failure fingerprints.
mod ci_outputs;
// M4 C6: CI artifacts past their 30 days.
mod ci_artifacts;
// Plan 17 P17-2: the forge/ai-eval check (ADR-0034).
mod ci_ai_eval;
// M4 C11: deployments over SSH.
pub(crate) mod deploy;
// M4 C12: due pipeline schedules and their `ci.schedule_fire` jobs.
pub(crate) mod ci_schedules;
// M4 C12: the `spec.publish` job (plan 04 §6 spec-publish).
mod in_app_retention;
mod spec_publish;
// ── end check run retention ──
// ── M2 MR6: the session purge ──
mod session_purge;
// ── end M2 MR6 ──
// ── C5: event subscribers ──
mod subscribers;
// ── end C5 ──
// ── M3 I2: the webhook lane (own runner) and the delivery retention ──
pub(crate) mod webhooks;
// ── end M3 I2 ──
mod supervise;
// ADR-0016 Amendment 2026-11-12: `work_items.relink`.
mod work_items;

use notify_lane::{NotifyLane, NotifyTask};
use provision::Storage;
use supervise::{supervise, Next, Runner};

/// The sequencer's period (ADR-0016 §7).
const SEQUENCER_PERIOD: Duration = Duration::from_millis(200);
/// The longest wait after repeated failures.
const MAX_BACKOFF: Duration = Duration::from_secs(5);

pub fn worker(cfg: &Config) -> Result<String, ForgeError> {
    let database = &cfg.database;
    // Like serve: the migration and maintenance credentials stay out of the
    // long-running processes (ADR-0018).
    database.reject_privileged_logins()?;
    // The worker seals the audit log: no keys, no start (ADR-0018 §4).
    let keys = Arc::new(cfg.audit.require_seal_keys()?);
    // No storage, no start: provisioning would only fail (D4 MR3b).
    let storage = Storage::from_config(cfg)?;
    // M3 O1: no job or webhook runs before `forge restore finish`.
    crate::restore::refuse_if_pending(storage.root.path())?;
    // M3 O3: the prune grace against the merge window, before anything runs.
    maintenance::check_settings(&cfg.maintenance)?;
    // M3 N1: mail lane inputs (the lane itself is built after the database).
    let notify = cfg.notify.enabled.then(|| NotifyLane {
        cfg: cfg.notify.clone(), // clone: the lane owns its settings
        origin: cfg.web.base_url().map(|u| u.origin().to_owned()),
    });
    block_on(async {
        // ADR-0036: deployments and spec releases stage portal news only when on.
        let db = Db::connect(database)
            .await?
            .with_portal_news(crate::portal::news_policy(cfg)?)
            .with_org_ages(crate::portal::org_ages(cfg));
        forge_db::check_schema(&db, &MIGRATOR).await?;
        // ADR-0038 §4: the org bindings' SQL reads the maximum ages there.
        forge_db::org_bindings::publish_ages(&db).await?;
        // Plan 18 S2: the job runners wait on the process's wake hub.
        let (db, wake_hub) = crate::wake::attach(db, cfg)?;
        // M3 O3: the database must know the window's time zone.
        forge_db::maintenance::local_minute(&db, &cfg.maintenance.time_zone).await?;
        let (stop, stopped) = watch::channel(false);
        let signal = tokio::spawn(async move {
            forge_web::server::shutdown_signal().await;
            // No receiver left means every task already ended: nothing to stop.
            let _ = stop.send(true);
        });
        tracing::info!(db_target = %db.target(), "forge.worker.started");
        // M3 O1: the authorization state copy outside the backup (its own
        // loop: a failed copy is logged and retried, never stops the worker).
        let state_copy = cfg.backup.state_copy_dir.is_some().then(|| {
            tokio::spawn(crate::state_copy::run_task(
                db.clone(),         // clone: the task's own pool handle
                cfg.backup.clone(), // clone: the task owns its settings
                stopped.clone(),    // clone: the task waits on its own receiver
            ))
        });
        // M3 I2: the webhook lane (keys and CA read now: a bad one stops the start).
        let webhook = WebhookLane {
            runner: webhooks::lane(&db, &cfg.webhook).await?,
            retention_days: cfg.webhook.delivery_retention_days,
        };
        // ADR-0036: the portal news lane (its token source and CA read now).
        let news = match crate::portal::news_sender(cfg, &db)? {
            Some(sender) => Some(portal_news::spawn(
                db.clone(), // clone: the lane's own pool handle
                portal_news::runner(&db, sender)?,
                stopped.clone(), // clone: the lane waits on its own receiver
            )),
            None => None,
        };
        // ADR-0038 §1: the org master's copy (its token source and CA read now).
        let org_master = crate::portal::org_master_sync(cfg, &db)?.map(|sync| {
            org_master::spawn(
                db.clone(), // clone: the task's own pool handle
                sync,
                &cfg.org,
                stopped.clone(), // clone: the task waits on its own receiver
            )
        });
        // ADR-0021 amendment 2026-12-02: the portal's members before they
        // sign in (its token source and CA read now).
        let members = crate::portal::directory_sync(cfg, &db)?.map(|sync| {
            directory_sync::spawn(
                db.clone(), // clone: the task's own pool handle
                sync,
                cfg.auth.directory.interval,
                stopped.clone(), // clone: the task waits on its own receiver
            )
        });
        // Plan 19 L5-3: the LLM gateway (enabled only by llm.enabled) and the
        // records' upkeep (always).
        let llm = llm::start(
            &cfg.llm,
            &cfg.agent,
            &cfg.maintenance.time_zone,
            &db,
            &storage,
            &stopped,
        )?;
        let purger = purge::Purger::new(&db, storage.root.clone()); // clone: the purge's own handle
        let purge = Some(PurgeTask {
            purger,
            interval: cfg.hosting.purge_interval,
            session_interval: cfg.web.session_purge_interval,
        });
        let result = run_full(
            &db,
            keys,
            &storage,
            purge,
            (
                &cfg.review,
                Some((&cfg.maintenance, &cfg.mirror)),
                notify.as_ref(),
            ),
            // M4 C11: deployments only with the deploy key.
            (
                webhook,
                deploy::DeployLane::from_config(&cfg.deploy, deploy::target_policy(cfg)),
            ),
            stopped,
        )
        .await;
        if let Some(task) = state_copy {
            task.abort();
        }
        if let Some(task) = news {
            task.abort();
        }
        if let Some(task) = org_master {
            task.abort();
        }
        if let Some(task) = members {
            task.abort();
        }
        llm.abort();
        signal.abort();
        crate::wake::stop(&wake_hub).await;
        db.close().await;
        tracing::info!("forge.worker.stopped");
        // A failure is logged once by the CLI boundary (main::report).
        result.map(|()| String::new())
    })
}

/// A background task of the worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Task {
    /// `forge.assign_seq` + NOTIFY (forge-db `sequencer::run_once`).
    Sequencer,
    /// One job per run (forge-db `jobs::JobRunner::run_once`), in
    /// `review.worker_job_concurrency` tasks (`run_all`).
    JobRunner,
    /// One prepare job per run (forge-db
    /// `jobs::JobRunner::run_reserved_once`), in
    /// `review.worker_prepare_slots` tasks (`run_all`; none at 0).
    JobLane,
    /// Expired leases (forge-db `jobs::JobRunner::reap_and_report`).
    JobReaper,
    /// The audit seal (forge-db `seal::seal_due`, ADR-0018 §4).
    AuditSeal,
    // ── C5: event subscribers ──
    /// Every registered subscriber (forge-db `subscribers::Dispatcher`).
    Subscribers,
    // ── end C5 ──
    // ── D5 MR4 ──
    /// The purge of expired projects (`purge::run_purge`).
    Purge,
    // ── end D5 MR4 ──
    /// The purge of ended web sessions (`session_purge`, M2 MR6).
    SessionPurge,
    /// Stale and deferred mergeability checks (`mergeability_sweep`, M3 R2).
    MergeabilitySweep,
    /// Expired CODEOWNERS suspensions recorded (`codeowners_restore`, M3 R6).
    CodeownersRestore,
    /// Events past the retention period (`events_retention`, M3 I1c).
    EventsRetention,
    /// Check runs past `review.check_run_retention_days` (`check_run_retention`).
    CheckRunRetention,
    /// Old in-app notifications (`in_app_retention`, M3 U4).
    InAppRetention,
    /// Expired pending act-as assertions rejected (`act_as_sweep`, M3 S2).
    ActAsSweep,
    /// Replaced device tokens retired and stale device authorizations
    /// expired (`device_sweep`, plan 24).
    DeviceSweep,
    /// CI jobs whose runner's lease ended taken back; jobs waiting with no
    /// runner alerted (`ci_leases`, M4 C3).
    CiLeaseReaper,
    /// The `ci/pipeline` checks written and the failed jobs fingerprinted
    /// (`ci_outputs`, M4 C5).
    CiOutputs,
    /// CI artifacts past their 30 days removed (`ci_artifacts`, M4 C6).
    CiArtifactExpiry,
    /// The `forge/ai-eval` checks of the pipelines that declare the AI
    /// evaluation report (`ci_ai_eval`, plan 17 P17-2), with the storage.
    CiAiEval,
    /// Deployments over SSH (`deploy`, M4 C11), with `deploy.ssh_key_file`.
    DeployRunner,
    /// Due pipeline schedules claimed (`ci_schedules`, M4 C12).
    CiSchedules,
    /// Dead `check.spec_drift` jobs answered with `error` (`spec_drift_sweep`, M3 X2).
    SpecDriftSweep,
    /// Dead `check.risk` jobs answered with `error` (`risk_sweep`, M3 X7).
    RiskSweep,
    /// Dead `check.spec_index` jobs answered with `error` (`spec_index_sweep`, M3 X4).
    SpecIndexSweep,
    /// The checks of dead `merge_request.prepare` jobs answered with
    /// `error` (`prepare_sweep`, plan 18 S6).
    PrepareSweep,
    // ── M3 O3 ──
    /// The maintenance's own job runner (`maintenance`).
    MaintenanceRunner,
    /// The nightly maintenance schedule (`maintenance::run_schedule`).
    MaintenanceSchedule,
    // ── end M3 O3 ──
    // ── M3 O2 ──
    /// The mirror lane's own job runner (`mirror`), with `mirror.credentials_dir`.
    MirrorRunner,
    /// Mirrors waiting past `mirror.lag_alert_secs` (`mirror::run_lag`).
    MirrorLag,
    // ── end M3 O2 ──
    // ── M3 N1 ──
    /// The notification lane's own job runner (`notify_lane`).
    NotifyRunner,
    // ── end M3 N1 ──
    // ── M3 I2 ──
    /// The webhook lane's own job runner (`webhooks`).
    WebhookRunner,
    /// Finished deliveries past `webhook.delivery_retention_days`.
    WebhookRetention,
    // ── end M3 I2 ──
}

/// The webhook lane (M3 I2): its own runner when `webhook.secret_keys_file`
/// is configured, and the delivery retention's period in days.
#[derive(Clone)]
pub(crate) struct WebhookLane {
    pub(crate) runner: Option<Arc<JobRunner>>,
    pub(crate) retention_days: u32,
}

impl Default for WebhookLane {
    fn default() -> Self {
        Self {
            runner: None,
            retention_days: forge_core::config::WebhookConfig::DEFAULT_RETENTION_DAYS,
        }
    }
}

/// The maintenance lane (M3 O3): its own job runner and its settings; and
/// the push mirror lane (M3 O2) beside it — both need the storage and are
/// built by `forge worker` only.
#[derive(Clone)]
pub(crate) struct MaintenanceTask {
    pub(crate) runner: Arc<JobRunner>,
    pub(crate) cfg: MaintenanceConfig,
    /// The mirror's own runner (`None` without `mirror.credentials_dir`).
    pub(crate) mirror_runner: Option<Arc<JobRunner>>,
    /// `mirror.lag_alert_secs`.
    pub(crate) mirror_lag: Duration,
}

/// The purge tasks' handles and periods (`hosting.purge_interval_secs`;
/// M2 MR6: the session purge's `web.session_purge_interval_secs`).
#[derive(Clone)]
pub(crate) struct PurgeTask {
    pub(crate) purger: purge::Purger,
    pub(crate) interval: Duration,
    pub(crate) session_interval: Duration,
}

/// Every task of this worker.
#[cfg(test)]
fn tasks(
    registry: &Registry,
    purge: Option<&PurgeTask>,
    maintenance: Option<&MaintenanceTask>,
    webhook: &WebhookLane,
) -> Vec<Task> {
    tasks_with(registry, purge, maintenance, None, webhook)
}

/// [`tasks`] with the notification lane's runner when given (M3 N1).
fn tasks_with(
    registry: &Registry,
    purge: Option<&PurgeTask>,
    maintenance: Option<&MaintenanceTask>,
    notify: Option<&NotifyTask>,
    webhook: &WebhookLane,
) -> Vec<Task> {
    let mut tasks = vec![
        Task::Sequencer,
        Task::JobRunner,
        Task::JobReaper,
        Task::AuditSeal,
        // M3 R2: needs only the database.
        Task::MergeabilitySweep,
        // M3 R6: needs only the database.
        Task::CodeownersRestore,
        // M3 I1c: needs only the database.
        Task::EventsRetention,
        // Check runs: needs only the database.
        Task::CheckRunRetention,
        // M3 U4: needs only the database.
        Task::InAppRetention,
        // M3 S2: needs only the database.
        Task::ActAsSweep,
        // Plan 24: needs only the database.
        Task::DeviceSweep,
        // M4 C3: needs only the database.
        Task::CiLeaseReaper,
        // M4 C5: needs only the database.
        Task::CiOutputs,
        // M4 C12: needs only the database (the fire jobs run on the runner).
        Task::CiSchedules,
        // M3 X2: needs only the database.
        Task::SpecDriftSweep,
        // M3 X7: needs only the database.
        Task::RiskSweep,
        // M3 X4: needs only the database.
        Task::SpecIndexSweep,
        // Plan 18 S6: needs only the database.
        Task::PrepareSweep,
        // M3 I2: needs only the database.
        Task::WebhookRetention,
    ];
    // ── M3 I2: the lane only with the secret keys ──
    if webhook.runner.is_some() {
        tasks.push(Task::WebhookRunner);
    }
    // ── C5: no subscriber, no task (and no LISTEN connection) ──
    if !registry.is_empty() {
        tasks.push(Task::Subscribers);
    }
    // ── end C5 ──
    // ── D5 MR4: the purge needs the storage root (not in the loop tests) ──
    if purge.is_some() {
        tasks.push(Task::Purge);
        tasks.push(Task::SessionPurge);
    }
    // ── M3 O3: only with the storage (not in the loop tests) ──
    if let Some(m) = maintenance {
        // M4 C6: the artifact files live under the storage root.
        tasks.push(Task::CiArtifactExpiry);
        // Plan 17 P17-2: the report files and the baselines are under it too.
        tasks.push(Task::CiAiEval);
        tasks.push(Task::MaintenanceRunner);
        tasks.push(Task::MaintenanceSchedule);
        // ── M3 O2: the lag sweep always, the runner with the credentials ──
        tasks.push(Task::MirrorLag);
        if m.mirror_runner.is_some() {
            tasks.push(Task::MirrorRunner);
        }
    }
    // ── M3 N1: only with the notification lane (notify.enabled) ──
    if notify.is_some() {
        tasks.push(Task::NotifyRunner);
    }
    tasks
}

// ── C5: the registered subscribers ──
/// The subscribers this worker runs: `merge-request-refresh` (M3 R1b, the
/// first in production: enqueues the version job on `repository.pushed`;
/// registered at the head on the first start, ADR-0016 §1; M3 R2: it also
/// enqueues the mergeability checks of a target push, at most
/// `review.mergeability_fanout_max`) and `work-item-sync` (M3 I1b,
/// `ordered`: the work item links and the events' work items; it stops and
/// alerts on an event it cannot process), `spec-drift` (M3 X2,
/// `independent`: the `check.spec_drift` job of each merge request
/// version), `risk` (M3 X7, `independent`: the `check.risk` job of the
/// same), `notify` (M3 N1, `independent`)
/// and `webhook-dispatch` (M3 I2, `independent`, with the webhook lane
/// only: it records each event's deliveries).
#[cfg(test)]
fn registry(review: &ReviewConfig) -> Result<Registry, ForgeError> {
    registry_with(review, None, None, false)
}

/// [`registry`] with the `notify` subscriber when the lane exists, and
/// `webhook-dispatch` when `webhooks` (the webhook lane exists).
fn registry_with(
    review: &ReviewConfig,
    notify: Option<&NotifyTask>,
    paused: Option<&Db>,
    webhooks: bool,
) -> Result<Registry, ForgeError> {
    let registry = Registry::new()
        // Plan 18 S4: a landing re-checks only the merge requests its paths
        // may interact with (`review.path_filter`; false: every one).
        .with(Arc::new(
            forge_db::review::MergeRequestRefresh::new(review.mergeability_fanout_max)
                .with_path_filter(review.path_filter)
                // Merge load test 2026-11-28 §7: one check per merge request
                // for the landings within `review.mergeability_coalesce_ms`.
                .with_mergeability_coalesce(review.mergeability_coalesce()),
        ))?
        .with(Arc::new(forge_db::work_items::WorkItemSync))?
        // M3 X2 (`independent`): every merge request version asks for its
        // `forge/spec-drift` run (the `check.spec_drift` job).
        .with(Arc::new(forge_db::checks::spec_drift::SpecDriftRequests))?
        // M3 X7 (`independent`): the same version asks for its `forge/risk`
        // run (the `check.risk` job).
        .with(Arc::new(forge_db::checks::risk::RiskRequests))?
        // M3 X4 (`independent`): every merge request version (and a work
        // item link change) asks for its `forge/spec-lint` and
        // `forge/spec-trace` runs (the `check.spec_index` job).
        .with(Arc::new(forge_db::checks::spec_index::SpecIndexRequests))?
        // M3 O2 (`independent`): a push to a mirrored repository marks it
        // waiting and enqueues its push (the job waits for the mirror lane;
        // the lag shows meanwhile).
        .with(Arc::new(forge_db::mirror::PushMirrorSubscriber))?
        // M4 C2 (`independent`): every push to a branch and every merge
        // request version asks for its CI pipeline (the
        // `ci.pipeline_create` job).
        .with(Arc::new(forge_db::pipelines::subscriber::PipelineRequests))?
        // M4 C10 (`independent`): a target branch's `ci/pipeline` failure on
        // a commit a merge produced asks for a revert draft (the
        // `merge_request.revert_draft` job, run by `forge serve`).
        .with(Arc::new(forge_db::review::reverts::RevertDrafts))?
        // M4 C14 (`independent`): a merge request's failed merge-result
        // pipeline or a new conflict records a queued autofix attempt (for
        // projects that turned autofix on; `forge serve` runs it).
        .with(Arc::new(forge_db::autofix::AutofixTriggers))?
        // Plan 20 K2 (`ordered`): project and merge request events refresh
        // their search entries (`forge search reindex` fills what came
        // before the subscriber).
        .with(Arc::new(forge_db::search::SearchIndex))?;
    // M3 I2: deliveries are recorded only when the lane can send them.
    let registry = if webhooks {
        registry.with(Arc::new(forge_integ::webhooks::WebhookDispatch))?
    } else {
        registry
    };
    // M3 N1 (`independent`): merge request events become notifications
    // when mail is configured; without it no mail is recorded at all (no
    // backlog that nothing would send). M3 U4: the in-app items are
    // recorded either way.
    match notify {
        Some(task) => {
            let subscriber: Arc<dyn forge_db::subscribers::Subscriber> =
                Arc::clone(&task.subscriber) as Arc<dyn forge_db::subscribers::Subscriber>;
            registry.with(subscriber)
        }
        // Mail off: the subscriber stays registered, records the in-app
        // items and no mail, so its cursor follows the head (no replay of
        // the disabled period on enabling, no lag, retention not held back).
        None => match paused {
            Some(db) => registry.with(Arc::new(forge_notify::Notify::paused(db)?)),
            None => Ok(registry),
        },
    }
}
// ── end C5 ──

/// What the runs of the tasks share.
#[derive(Clone)]
struct Shared {
    db: Db,
    jobs: Arc<JobRunner>,
    /// How long a job in progress may finish after a shutdown request.
    grace: Duration,
    shutdown: watch::Receiver<bool>,
    seal_keys: Arc<SealKeys>,
    /// The last seal left rows: the next one seals at once.
    seal_draining: Arc<AtomicBool>,
    // ── C5 ──
    /// The subscribers of the `subscribers` task.
    registry: Registry,
    // ── end C5 ──
    // ── D5 MR4 ──
    purge: Option<PurgeTask>,
    // ── end D5 MR4 ──
    /// The repositories (M3 R2: the mergeability sweep reads target tips;
    /// `None` in the loop tests, which then skip that part).
    storage: Option<Storage>,
    /// The maintenance lane (M3 O3); `None` in the loop tests.
    maintenance: Option<MaintenanceTask>,
    /// The notification lane (M3 N1); `None` unless `notify.enabled`.
    notify: Option<NotifyTask>,
    /// `review.check_run_retention_days`.
    check_run_retention_days: u32,
    /// The webhook lane (M3 I2).
    webhook: WebhookLane,
    /// The deployment lane (M4 C11); `None` without `deploy.ssh_key_file`.
    deploy: Option<deploy::DeployLane>,
}

impl Task {
    fn name(self) -> &'static str {
        match self {
            Self::Sequencer => "sequencer",
            Self::JobRunner => "job_runner",
            Self::JobLane => "job_lane",
            Self::JobReaper => "job_reaper",
            Self::AuditSeal => "audit_seal",
            Self::Subscribers => subscribers::NAME,
            Self::Purge => purge::NAME,
            Self::SessionPurge => session_purge::NAME,
            Self::MergeabilitySweep => mergeability_sweep::NAME,
            Self::CodeownersRestore => codeowners_restore::NAME,
            Self::EventsRetention => events_retention::NAME,
            Self::CheckRunRetention => check_run_retention::NAME,
            Self::InAppRetention => in_app_retention::NAME,
            Self::ActAsSweep => act_as_sweep::NAME,
            Self::DeviceSweep => device_sweep::NAME,
            Self::CiLeaseReaper => ci_leases::NAME,
            Self::CiOutputs => ci_outputs::NAME,
            Self::CiArtifactExpiry => ci_artifacts::NAME,
            Self::CiAiEval => ci_ai_eval::NAME,
            Self::DeployRunner => deploy::NAME,
            Self::CiSchedules => ci_schedules::NAME,
            Self::SpecDriftSweep => spec_drift_sweep::NAME,
            Self::RiskSweep => risk_sweep::NAME,
            Self::SpecIndexSweep => spec_index_sweep::NAME,
            Self::PrepareSweep => prepare_sweep::NAME,
            Self::MaintenanceRunner => maintenance::RUNNER_NAME,
            Self::MaintenanceSchedule => maintenance::SCHEDULE_NAME,
            Self::MirrorRunner => mirror::RUNNER_NAME,
            Self::MirrorLag => mirror::LAG_NAME,
            Self::WebhookRunner => webhooks::RUNNER_NAME,
            Self::WebhookRetention => webhooks::RETENTION_NAME,
            Self::NotifyRunner => notify_lane::RUNNER_NAME,
        }
    }

    fn period(self, shared: &Shared) -> Duration {
        match self {
            Self::Sequencer => SEQUENCER_PERIOD,
            Self::JobRunner => jobs::JOB_POLL_PERIOD,
            Self::JobLane => jobs::JOB_POLL_PERIOD,
            Self::JobReaper => jobs::REAP_PERIOD,
            Self::AuditSeal => seal::SEAL_POLL_PERIOD,
            Self::Subscribers => subscribers::PERIOD,
            // Without a purge configuration the task is not started (`tasks`).
            Self::Purge => shared
                .purge
                .as_ref()
                .map_or(MAX_BACKOFF, |purge| purge.interval),
            Self::SessionPurge => shared
                .purge
                .as_ref()
                .map_or(MAX_BACKOFF, |purge| purge.session_interval),
            Self::MergeabilitySweep => mergeability_sweep::PERIOD,
            Self::CodeownersRestore => codeowners_restore::PERIOD,
            Self::EventsRetention => events_retention::PERIOD,
            Self::CheckRunRetention => check_run_retention::PERIOD,
            Self::InAppRetention => in_app_retention::PERIOD,
            Self::ActAsSweep => act_as_sweep::PERIOD,
            Self::DeviceSweep => device_sweep::PERIOD,
            Self::CiLeaseReaper => ci_leases::PERIOD,
            Self::CiOutputs => ci_outputs::PERIOD,
            Self::CiArtifactExpiry => ci_artifacts::PERIOD,
            Self::CiAiEval => ci_ai_eval::PERIOD,
            Self::DeployRunner => deploy::PERIOD,
            Self::CiSchedules => ci_schedules::PERIOD,
            Self::SpecDriftSweep => spec_drift_sweep::PERIOD,
            Self::RiskSweep => risk_sweep::PERIOD,
            Self::SpecIndexSweep => spec_index_sweep::PERIOD,
            Self::PrepareSweep => prepare_sweep::PERIOD,
            Self::MaintenanceRunner => jobs::JOB_POLL_PERIOD,
            Self::MaintenanceSchedule => maintenance::SCHEDULE_PERIOD,
            Self::MirrorRunner => jobs::JOB_POLL_PERIOD,
            Self::MirrorLag => mirror::LAG_PERIOD,
            Self::WebhookRunner => jobs::JOB_POLL_PERIOD,
            Self::WebhookRetention => webhooks::RETENTION_PERIOD,
            Self::NotifyRunner => jobs::JOB_POLL_PERIOD,
        }
    }

    /// The task as the supervisor runs it, with its own handles.
    fn runner(self, shared: &Shared) -> Runner {
        // ── C5: the dispatcher keeps state between runs ──
        if self == Self::Subscribers {
            return subscribers::runner(&shared.db, &shared.registry);
        }
        // ── end C5 ──
        let shared = shared.clone(); // clone: pool handles and Arcs, one set per task
        Runner {
            name: self.name(),
            period: self.period(&shared),
            run: Box::new(move || {
                let shared = shared.clone(); // clone: each run future owns its handles
                Box::pin(async move { self.run(&shared).await })
            }),
        }
    }

    /// One run, bounded by the callee's own timeout (the job runner also by
    /// the shutdown grace).
    async fn run(self, shared: &Shared) -> Result<Next, ForgeError> {
        let db = &shared.db;
        match self {
            Self::JobRunner => {
                let stop = shared.shutdown.clone(); // clone: the run waits on its own receiver
                jobs::run_job(&shared.jobs, shared.grace, stop).await
            }
            Self::JobLane => {
                let stop = shared.shutdown.clone(); // clone: the run waits on its own receiver
                jobs::run_reserved_job(&shared.jobs, shared.grace, stop).await
            }
            Self::JobReaper => jobs::reap(&shared.jobs).await,
            Self::AuditSeal => seal::run_seal(db, &shared.seal_keys, &shared.seal_draining).await,
            Self::Purge => match shared.purge.as_ref() {
                Some(purge) => purge::run_purge(&purge.purger).await,
                // `tasks` starts it only with a configuration: reaching this is a bug.
                None => Err(ForgeError::new(ErrorCode::Internal)
                    .with_context("operation", "worker_task")
                    .with_context("task", self.name())
                    .with_context("reason", "purge_unconfigured")),
            },
            Self::SessionPurge => session_purge::run_session_purge(db).await,
            Self::MergeabilitySweep => {
                mergeability_sweep::run_mergeability_sweep(db, shared.storage.as_ref()).await
            }
            Self::CodeownersRestore => codeowners_restore::run_codeowners_restore(db).await,
            Self::SpecDriftSweep => spec_drift_sweep::run_spec_drift_sweep(db).await,
            Self::RiskSweep => risk_sweep::run_risk_sweep(db).await,
            Self::SpecIndexSweep => spec_index_sweep::run_spec_index_sweep(db).await,
            Self::PrepareSweep => prepare_sweep::run_prepare_sweep(db).await,
            Self::EventsRetention => events_retention::run_events_retention(db).await,
            Self::CheckRunRetention => {
                check_run_retention::run_check_run_retention(db, shared.check_run_retention_days)
                    .await
            }
            Self::ActAsSweep => act_as_sweep::run_act_as_sweep(db).await,
            Self::DeviceSweep => device_sweep::run_device_sweep(db).await,
            Self::CiLeaseReaper => ci_leases::run_ci_lease_reaper(db).await,
            Self::CiOutputs => ci_outputs::run_ci_outputs(db).await,
            Self::CiSchedules => ci_schedules::run_ci_schedules(db).await,
            Self::CiArtifactExpiry => match shared.storage.as_ref() {
                Some(storage) => {
                    let store = forge_pipelines::artifacts::ArtifactStore::new(storage.root.path());
                    ci_artifacts::run_ci_artifact_expiry(db, &store).await
                }
                None => Err(self.unconfigured()),
            },
            Self::CiAiEval => match shared.storage.as_ref() {
                Some(storage) => ci_ai_eval::run_ci_ai_eval(db, storage).await,
                None => Err(self.unconfigured()),
            },
            Self::InAppRetention => in_app_retention::run_in_app_retention(db).await,
            Self::DeployRunner => match shared.deploy.as_ref() {
                Some(lane) => deploy::run_deploy(db, lane).await,
                None => Err(self.unconfigured()),
            },
            Self::MaintenanceRunner => match shared.maintenance.as_ref() {
                Some(m) => {
                    let stop = shared.shutdown.clone(); // clone: the run waits on its own receiver
                    jobs::run_job(&m.runner, shared.grace, stop).await
                }
                None => Err(self.unconfigured()),
            },
            Self::MaintenanceSchedule => match shared.maintenance.as_ref() {
                Some(m) => maintenance::run_schedule(db, &m.cfg).await,
                None => Err(self.unconfigured()),
            },
            Self::MirrorRunner => match shared
                .maintenance
                .as_ref()
                .and_then(|m| m.mirror_runner.as_ref())
            {
                Some(runner) => {
                    let stop = shared.shutdown.clone(); // clone: the run waits on its own receiver
                    jobs::run_job(runner, shared.grace, stop).await
                }
                None => Err(self.unconfigured()),
            },
            Self::MirrorLag => match shared.maintenance.as_ref() {
                Some(m) => mirror::run_lag(db, m.mirror_lag).await,
                None => Err(self.unconfigured()),
            },
            Self::WebhookRunner => match shared.webhook.runner.as_ref() {
                Some(runner) => {
                    let stop = shared.shutdown.clone(); // clone: the run waits on its own receiver
                    jobs::run_job(runner, shared.grace, stop).await
                }
                None => Err(self.unconfigured()),
            },
            Self::WebhookRetention => {
                webhooks::run_retention(db, shared.webhook.retention_days).await
            }
            Self::NotifyRunner => match shared.notify.as_ref() {
                Some(n) => {
                    let stop = shared.shutdown.clone(); // clone: the run waits on its own receiver
                    jobs::run_job(&n.runner, shared.grace, stop).await
                }
                None => Err(self.unconfigured()),
            },
            // `runner` hands this task its own runner: reaching this is a bug.
            Self::Subscribers => Err(ForgeError::new(ErrorCode::Internal)
                .with_context("operation", "worker_task")
                .with_context("task", self.name())
                .with_context("reason", "subscribers_without_dispatcher")),
            Self::Sequencer => {
                // Audit rows are not numbered yet: ADR-0018 §5 allows it only
                // after this process's own sink comparison succeeded, and
                // that per-process state arrives in C9. Events are numbered.
                let assigned =
                    sequencer::run_once(db, BatchSize::MAX, AuditSequencing::Skip).await?;
                if let Some(events) = assigned.events {
                    tracing::debug!(
                        task = self.name(),
                        from_seq = events.first(),
                        to_seq = events.last(),
                        "forge.worker.sequenced"
                    );
                }
                Ok(after_sequencing(assigned, BatchSize::MAX))
            }
        }
    }
}

impl Task {
    /// `tasks` starts the maintenance and notification tasks only with
    /// their lane: reaching this is a bug.
    fn unconfigured(self) -> ForgeError {
        ForgeError::new(ErrorCode::Internal)
            .with_context("operation", "worker_task")
            .with_context("task", self.name())
            .with_context("reason", "lane_unconfigured")
    }
}

/// A full batch (of events or audit rows) means more rows may wait: run
/// again at once instead of after the period.
fn after_sequencing(assigned: Assigned, batch: BatchSize) -> Next {
    let full = |r: Option<SeqRange>| r.is_some_and(|r| r.count() >= i64::from(batch.get()));
    if full(assigned.events) || full(assigned.audit) {
        Next::Immediately
    } else {
        Next::AfterPeriod
    }
}

/// Run every task until `shutdown` turns true (see `supervise`), with the
/// job handlers (creating repositories under `storage`), the subscribers of
/// this build and, when given, the purge (D5 MR4).
#[cfg(test)]
pub(crate) async fn run(
    db: &Db,
    keys: Arc<SealKeys>,
    storage: &Storage,
    purge: Option<PurgeTask>,
    review: &ReviewConfig,
    shutdown: watch::Receiver<bool>,
) -> Result<(), ForgeError> {
    run_full(
        db,
        keys,
        storage,
        purge,
        (review, None, None),
        (WebhookLane::default(), None),
        shutdown,
    )
    .await
}

/// [`run`] with the maintenance lane when `maintenance` is given (M3 O3:
/// `forge worker` always gives it; the loop tests do not).
pub(crate) async fn run_full(
    db: &Db,
    keys: Arc<SealKeys>,
    storage: &Storage,
    purge: Option<PurgeTask>,
    (review, maintenance, notify): (
        &ReviewConfig,
        Option<(&MaintenanceConfig, &MirrorConfig)>,
        Option<&NotifyLane>,
    ),
    // The webhook lane (M3 I2) and the deployment lane (M4 C11).
    (webhook, deploy): (WebhookLane, Option<deploy::DeployLane>),
    shutdown: watch::Receiver<bool>,
) -> Result<(), ForgeError> {
    let runner = jobs::main_runner(db, storage, review.worker_prepare_slots)?;
    let maintenance = match maintenance {
        Some((cfg, mirror_cfg)) => Some(MaintenanceTask {
            runner: Arc::new(maintenance::runner(db, storage, cfg)?),
            cfg: cfg.clone(), // clone: the lane owns its settings
            // M3 O2: the mirror lane (the credential files are read per push).
            mirror_runner: mirror::lane(db, storage, mirror_cfg).await?,
            mirror_lag: mirror_cfg.lag_alert,
        }),
        None => None,
    };
    // M3 N1: the relay's CA file and password are read now.
    let notify = notify
        .map(|lane| NotifyTask::new(db, lane, None))
        .transpose()?;
    run_all(
        db,
        (
            runner,
            review.worker_job_concurrency,
            review.worker_prepare_slots,
        ),
        registry_with(review, notify.as_ref(), Some(db), webhook.runner.is_some())?,
        jobs::SHUTDOWN_GRACE,
        keys,
        (
            purge,
            Some(storage.clone()), // clone: the sweep's own handles
            maintenance,
            notify,
            review.check_run_retention_days,
            webhook,
            deploy,
        ),
        shutdown,
    )
    .await
}

/// [`run_with`] with the notification lane built on `sender` (tests).
#[cfg(test)]
pub(crate) async fn run_with_notify(
    db: &Db,
    lane: &NotifyLane,
    sender: Option<Arc<dyn Sender>>,
    keys: Arc<SealKeys>,
    shutdown: watch::Receiver<bool>,
) -> Result<(), ForgeError> {
    let notify = NotifyTask::new(db, lane, sender)?;
    let runner = JobRunner::new(db.clone(), forge_db::jobs::WorkerId::generate()); // clone: pool handles
    run_all(
        db,
        (runner, 1, 0),
        registry_with(&ReviewConfig::default(), Some(&notify), None, false)?,
        Duration::from_secs(5),
        keys,
        (
            None,
            None,
            None,
            Some(notify),
            ReviewConfig::DEFAULT_CHECK_RUN_RETENTION_DAYS,
            WebhookLane::default(),
            None,
        ),
        shutdown,
    )
    .await
}

/// [`run`] with a given job runner, subscribers and shutdown grace, and no
/// purge (tests).
#[cfg(test)]
pub(crate) async fn run_with(
    db: &Db,
    runner: JobRunner,
    registry: Registry,
    grace: Duration,
    keys: Arc<SealKeys>,
    shutdown: watch::Receiver<bool>,
) -> Result<(), ForgeError> {
    run_all(
        db,
        (runner, 1, 0),
        registry,
        grace,
        keys,
        (
            None,
            None,
            None,
            None,
            ReviewConfig::DEFAULT_CHECK_RUN_RETENTION_DAYS,
            WebhookLane::default(),
            None,
        ),
        shutdown,
    )
    .await
}

/// What [`run_all`] runs besides the core tasks: the purge, the
/// repositories, the maintenance, notification, webhook and deployment
/// lanes, and `review.check_run_retention_days`.
type Lanes = (
    Option<PurgeTask>,
    Option<Storage>,
    Option<MaintenanceTask>,
    Option<NotifyTask>,
    u32,
    WebhookLane,
    Option<deploy::DeployLane>,
);

async fn run_all(
    db: &Db,
    // The main job runner, its number of slots (`review.worker_job_concurrency`)
    // and of prepare-lane slots (`review.worker_prepare_slots`).
    (runner, slots, prepare_slots): (JobRunner, u32, u32),
    registry: Registry,
    grace: Duration,
    keys: Arc<SealKeys>,
    // The purge (D5 MR4), the repositories (M3 R2 sweep) and the
    // maintenance lane (M3 O3), the notification lane (M3 N1) and the webhook
    // lane (M3 I2), when given; and `review.check_run_retention_days`.
    (purge, storage, maintenance, notify, check_run_retention_days, webhook, deploy): Lanes,
    shutdown: watch::Receiver<bool>,
) -> Result<(), ForgeError> {
    tracing::info!(
        worker_id = runner.worker_id().as_str(),
        job_kinds = runner.kinds().len(),
        job_slots = slots,
        prepare_slots = if runner.reserved_kinds().is_empty() {
            0
        } else {
            prepare_slots
        },
        "forge.worker.jobs"
    );
    if let Some(m) = &maintenance {
        tracing::info!(
            worker_id = m.runner.worker_id().as_str(),
            job_kinds = m.runner.kinds().len(),
            "forge.worker.maintenance_jobs"
        );
    }
    match &webhook.runner {
        Some(runner) => tracing::info!(
            worker_id = runner.worker_id().as_str(),
            "forge.worker.webhook_lane"
        ),
        None => tracing::info!(
            reason = "webhook.secret_keys_file not configured",
            "forge.worker.webhook_lane_off"
        ),
    }
    let shared = Shared {
        db: db.clone(), // clone: pool handles
        jobs: Arc::new(runner),
        grace,
        shutdown: shutdown.clone(), // clone: the job runner's own receiver
        seal_keys: keys,
        seal_draining: Arc::new(AtomicBool::new(false)),
        registry,
        purge,
        storage,
        maintenance,
        notify,
        check_run_retention_days,
        webhook,
        deploy,
    };
    let mut tasks = tasks_with(
        &shared.registry,
        shared.purge.as_ref(),
        shared.maintenance.as_ref(),
        shared.notify.as_ref(),
        &shared.webhook,
    );
    // M4 C11: the deployment lane only with the deploy key.
    match &shared.deploy {
        Some(_) => tasks.push(Task::DeployRunner),
        None => tracing::info!(
            reason = "deploy.ssh_key_file not configured",
            "forge.worker.deploy_lane_off"
        ),
    }
    let mut runners: Vec<Runner> = tasks.iter().map(|task| task.runner(&shared)).collect();
    // Merge load test 2026-11-17 (F2): the main job runner in `slots`
    // tasks (one is in `tasks`); they share its caps and ordering keys.
    // 2026-11-28 §7: and the prepare lane's tasks, when it is reserved.
    let lane = !shared.jobs.reserved_kinds().is_empty();
    if !lane {
        // Never silent: every prepare job then waits for a general slot.
        tracing::info!(
            reason = "review.worker_prepare_slots is 0 (unset: no room left in half of database.write_max_connections)",
            job_slots = slots,
            "forge.worker.prepare_lane_off"
        );
    }
    for task in job_slot_tasks(slots, if lane { prepare_slots } else { 0 }) {
        runners.push(task.runner(&shared));
    }
    supervise(runners, MAX_BACKOFF, shutdown).await
}

/// The job tasks [`run_all`] adds to the one `JobRunner` of [`tasks`]:
/// `slots - 1` more general runs and `prepare_slots` prepare-lane runs.
fn job_slot_tasks(slots: u32, prepare_slots: u32) -> Vec<Task> {
    let general = (1..slots.max(1)).map(|_| Task::JobRunner);
    general
        .chain((0..prepare_slots).map(|_| Task::JobLane))
        .collect()
}

#[cfg(test)]
mod jobs_tests;
#[cfg(test)]
pub(crate) mod loop_tests;
#[cfg(test)]
mod notify_tests;
#[cfg(test)]
mod seal_tests;
// ── C5: the subscribers task's tests live in subscribers_tests.rs ──
#[cfg(test)]
mod tests;
