//! The merge tasks of `forge serve` (M3 R4, ADR-0024 §4.2; ADR-0024
//! "実装で決めたこと（R4）"): the job `merge_request.merge` runs in the
//! process that serves the browse API, so the merge's ref writes drop the
//! same browse cache the next request reads (`Browser::invalidate`; the
//! worker process has no browse cache to drop). `forge worker` does not
//! register the kind, so only `forge serve` claims it; the worker's reaper
//! still requeues an expired lease.
//!
//! Two tasks (review round 1: a slow reconciliation never delays a merge),
//! each under a supervisor:
//!
//! - **runner**: one merge at a time (every second while idle, at once again
//!   after a job). A claim that fails backs off (1 s doubling to 30 s) and is
//!   logged on the first failure of a streak and then at most once a minute
//!   with the streak's count.
//! - **reconcile**: [`forge_review::Merger::reconcile`] every
//!   [`RECONCILE_PERIOD`], each pass bounded by [`PASS_TIMEOUT`] and stopped
//!   at once by a shutdown. Each pass logs a heartbeat (info, once a minute,
//!   `forge.serve.merge_reconcile_pass` with the pass's counts); `forge
//!   doctor`'s `review.merges` reports attempts the reconciliation has left
//!   past their bound (it is not running, or fails every pass).
//! - **supervisor**: a task that ends while serve is not stopping (a panic,
//!   an unexpected return) is logged once as `FG-SYS-0005` ServeFailed
//!   (`operation=merge_task_exited`, `task`, `panicked`) and started again
//!   after a backoff (1 s doubling to 30 s, reset after a minute of running).
//!
//! The handler: success or a decision (a refusal, a conflict, a lost
//! compare-and-swap) completes the job; a failure that may pass later
//! ([`retryable`]) is retried with the queue's backoff; on the last attempt,
//! or a failure that can never pass, an attempt that never passed the fence
//! ends `superseded reason=job_failed` (`Merger::give_up`) before the job
//! dies.

use std::sync::Arc;
use std::time::Duration;

use forge_core::{telemetry, RequestId};
use forge_db::jobs::{ClaimedJob, JobFailure, JobFuture, JobHandler, JobKind, JobRunner, WorkerId};
use forge_db::review::merges::{merge_payload, MERGE_JOB};
use forge_db::Db;
use forge_errors::{ErrorCode, ForgeError};
use forge_review::Merger;
use tokio::sync::watch;
use tokio::task::{JoinError, JoinHandle};

/// How often an idle runner without a wake hub looks for a merge.
const POLL_PERIOD: Duration = Duration::from_secs(1);
/// How often stuck attempts are reconciled.
pub(crate) const RECONCILE_PERIOD: Duration = Duration::from_secs(60);
/// The most one reconciliation pass may take.
pub(crate) const PASS_TIMEOUT: Duration = Duration::from_secs(50);
/// How long a merge in progress may finish after a shutdown request.
pub(crate) const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);
/// The backoff of a failing claim and of a restarted task.
const BACKOFF_MIN: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(30);
/// A failure streak is logged at most this often after its first line.
const LOG_EVERY: Duration = Duration::from_secs(60);
/// A task that ran this long before it ended restarts without backoff.
const HEALTHY_RUN: Duration = Duration::from_secs(60);

/// The handler of `merge_request.merge`.
pub(crate) struct MergeHandler {
    kind: JobKind,
    merger: Arc<Merger>,
}

impl MergeHandler {
    pub(crate) fn new(merger: Arc<Merger>) -> Result<Self, ForgeError> {
        let kind = JobKind::parse(MERGE_JOB).ok_or_else(|| {
            ForgeError::new(ErrorCode::Internal)
                .with_context("reason", "invalid_job_kind")
                .with_context("kind", MERGE_JOB)
        })?;
        Ok(Self { kind, merger })
    }
}

/// Whether a failed run may pass later. Exhaustive over [`ErrorCode`]
/// (review round 1: a new code is a compile error here until it is
/// classified, never an implicit "permanent").
pub(crate) fn retryable(e: &ForgeError) -> bool {
    match e.code() {
        // git, storage and the database (the merge lock busy or lost, a
        // locked ref: FG-DB-0002), a repository still provisioning, and
        // FG-REVIEW-0009 (the attempt stays `executing`: the retry asks git).
        ErrorCode::GitUnavailable
        | ErrorCode::GitTimeout
        | ErrorCode::GitProcessFailed
        | ErrorCode::GitBusy
        | ErrorCode::GitBatchFailed
        | ErrorCode::StorageIoFailed
        | ErrorCode::RepositoryNotReady
        | ErrorCode::DbUnavailable
        | ErrorCode::DbQueryFailed
        | ErrorCode::MergeExecutionFailed => true,
        // Decisions, broken invariants and everything else: dead at once.
        ErrorCode::Internal
        | ErrorCode::ConfigInvalid
        | ErrorCode::UnknownErrorCode
        | ErrorCode::GitOutputTooLarge
        | ErrorCode::InvalidRefName
        | ErrorCode::StoragePathRejected
        | ErrorCode::StorageMissing
        | ErrorCode::RepoPathOccupied
        | ErrorCode::NotFound
        | ErrorCode::PendingDeletion
        | ErrorCode::NamespacePathInvalid
        | ErrorCode::NamespacePathReserved
        | ErrorCode::NamespacePathTaken
        | ErrorCode::MembershipConflict
        | ErrorCode::GroupRequestInvalid
        | ErrorCode::RepositoryProvisioningStuck
        | ErrorCode::ProtectedRefRuleInvalid
        | ErrorCode::ProjectRequestInvalid
        | ErrorCode::TransferInvalid
        | ErrorCode::ProtectedRefPatternTaken
        | ErrorCode::RenameRateLimited
        | ErrorCode::RestoreUnavailable
        | ErrorCode::RepositoryPurgeStuck
        | ErrorCode::PurgeBatchIncomplete
        | ErrorCode::NamespaceMoveContended
        | ErrorCode::RepositoryPathNotResolved
        // M3 X1 / X2: content outcomes of the spec references (never a merge's).
        | ErrorCode::RepoConfigInvalid
        | ErrorCode::SpecVersionNotFound
        | ErrorCode::SpecRepositoryUnavailable
        | ErrorCode::SpecVersionBehind
        // M3 X4: content outcomes of the spec index (never a merge's).
        | ErrorCode::SpecLintProblem
        | ErrorCode::RequirementUntested
        | ErrorCode::RequirementTagUnknown
        | ErrorCode::SpecIndexIncomplete
        // Plan 13 stage 2: document lint outcomes (never a merge's).
        | ErrorCode::DocLintProblem
        | ErrorCode::DocIndexBounded
        | ErrorCode::DoctypeDefinitionInvalid
        | ErrorCode::DocFormatWouldChange
        // Plan 13 Q13: an answer of the migration setting's route.
        | ErrorCode::DocLintMigrationUntilInvalid
        | ErrorCode::DocRevisionOpen
        | ErrorCode::DocEditClaimHeld
        // a-burst 2026-11-28: a create refused because the rule went unchecked.
        | ErrorCode::DocRevisionUnchecked
        // Plan 20 W3: a lint warning of the wiki references (never a merge's).
        | ErrorCode::WikiReferenceBroken
        // M3 X5: answers of the context API (never a merge's).
        | ErrorCode::RequirementNotFound
        | ErrorCode::VisibilityAboveParent
        | ErrorCode::ContextWithheld
        // Plan 06 D-5 safety net: a whole copy refused to an agent (git
        // routes; never a merge's).
        | ErrorCode::RepositoryCopyWithheld
        | ErrorCode::SshKeyInvalid
        // M3 X7: notices named in a `forge/risk` run (never a merge's).
        | ErrorCode::RiskStop
        | ErrorCode::RiskWarn
        | ErrorCode::RiskNotAssessed
        | ErrorCode::AutoMergeStopped
        | ErrorCode::AutoMergeEmergencyStopped
        | ErrorCode::AutoMergeScanFailed
        // M4 close: `full` not allowed on the instance (never a merge's).
        | ErrorCode::AutoMergeFullNotAllowed
        // M4 C14: the autofix's own outcomes (never a merge's).
        | ErrorCode::AutofixCandidateInvalid
        | ErrorCode::AutofixLandingRaced
        | ErrorCode::AutofixFixerFailed
        | ErrorCode::AutofixProposalOnly
        | ErrorCode::AutofixPushDenied
        // M4 C1: a `.forge-ci.yml` content outcome (never a merge's).
        | ErrorCode::CiConfigInvalid
        // M4 C2: pipeline outcomes (never a merge's).
        | ErrorCode::PipelineCreateFailed
        | ErrorCode::PipelineStateConflict
        | ErrorCode::JobLeaseLost
        | ErrorCode::NoRunnerAvailable
        | ErrorCode::JobLogTooLarge
        // M4 C4: the runner host's, never a merge's.
        | ErrorCode::ContainerStartFailed
        | ErrorCode::JobDefinitionMismatch
        | ErrorCode::JobFetchFailed
        | ErrorCode::JobTimedOut
        | ErrorCode::JobImageNotAllowed
        | ErrorCode::JobWorkspaceTooLarge
        | ErrorCode::ServiceStartFailed
        | ErrorCode::GpuUnavailable
        | ErrorCode::ModelStoreUnverified
        | ErrorCode::JobIsolationUnsafe
        // M4 C8: the merge queue's own outcomes (its landing never runs
        // the merge job).
        | ErrorCode::MergeQueueChecksFailed
        | ErrorCode::MergeQueueDocLintFailed
        | ErrorCode::MergeQueueStalled
        | ErrorCode::MergeQueueEntryRefused
        // M4 C6: CI secrets and artifacts, never a merge's.
        | ErrorCode::SecretKeyUnavailable
        | ErrorCode::SecretOnUnprotectedRef
        | ErrorCode::SecretNotDefined
        | ErrorCode::ArtifactTooLarge
        | ErrorCode::ArtifactTransferFailed
        | ErrorCode::SecretInArtifact
        | ErrorCode::ArtifactQuotaExceeded
        // M4 C11: deployments, never a merge's.
        | ErrorCode::DeployApprovalRequired
        | ErrorCode::DeployFrozen
        | ErrorCode::DeployTargetUnreachable
        | ErrorCode::HostKeyMismatch
        | ErrorCode::HealthCheckFailed
        | ErrorCode::RollbackFailed
        | ErrorCode::DeployScriptFailed
        | ErrorCode::DeployKeyUnavailable
        | ErrorCode::DeploySelfApprovalRefused
        | ErrorCode::DeploymentStateConflict
        | ErrorCode::DeployCommitNotAllowed
        | ErrorCode::DeploymentAbandoned
        | ErrorCode::DeployTargetNotAllowed
        // M4 C12: pipeline schedules, never a merge's.
        | ErrorCode::ScheduleOwnerNotAllowed
        | ErrorCode::ScheduleLimitReached
        | ErrorCode::ScheduleRateLimited
        // Plan 17 P17-2: the forge/ai-eval check's codes (never a merge's).
        | ErrorCode::BenchUnavailable
        | ErrorCode::BaselineMissing
        | ErrorCode::EvalRegression
        | ErrorCode::CaseNotReproducing
        | ErrorCode::EvalReportInvalid
        | ErrorCode::BundleReleaseRefused
        | ErrorCode::BundleDeployRefused
        | ErrorCode::BundleWithdrawRefused
        // Plan 17 P17-3: the AI asset lint's (gstn, never a merge's).
        | ErrorCode::AiAssetInvalid
        // Plan 20 (ADR-0040): search (never a merge's).
        | ErrorCode::SearchUnavailable
        | ErrorCode::SearchIndexItemFailed
        // Plan 19 L5-1: the local LLM's (advice only, never a merge's).
        | ErrorCode::LlmOutputInvalid
        | ErrorCode::LlmInputRefused
        | ErrorCode::LlmEvidenceInvalid
        | ErrorCode::LlmUnavailable
        | ErrorCode::LlmModelDigestMismatch
        | ErrorCode::LlmQueueDeadline
        // Plan 17 P17-10: the AI asset draft's (a proposal, never a merge's).
        | ErrorCode::AiAssetDraftRefused
        // Plan 16 A11: the recommendation without LLM reasons (never a merge's).
        | ErrorCode::RecommendDegraded
        // Plan 19 §8.2: asking the first pass again (a person's, never a merge's).
        | ErrorCode::AiReviewRerunRefused
        // Plan 22 stage 1: the AI merge risk layer (shadow, never a merge's).
        | ErrorCode::LlmMergeRiskUnavailable
        | ErrorCode::LlmMergeRiskEvidenceRejected
        // Plan 23: the content translation (never a merge's).
        | ErrorCode::TranslationOutputInvalid
        // Plan 19 L5-7: forge diagnose's (an operator command, never a merge's).
        | ErrorCode::DiagnoseSourceUnreadable
        // Plan 20 W1/W2: the wiki link (never a merge's).
        | ErrorCode::WikiLinkRefused
        | ErrorCode::WikiProvisionFailed
        // Plan 20 N1: personal notes (never a merge's).
        | ErrorCode::NotesProjectMissing
        | ErrorCode::NotesCreateRefused
        | ErrorCode::NotesProvisionFailed
        | ErrorCode::Unauthenticated
        | ErrorCode::InsufficientScope
        | ErrorCode::Forbidden
        | ErrorCode::AccountDisabled
        | ErrorCode::UserEmailTaken
        | ErrorCode::UserRequestInvalid
        | ErrorCode::UserIdentifierTaken
        | ErrorCode::TokenRequestInvalid
        | ErrorCode::AdministrationConflict
        | ErrorCode::AdministrationOrphaned
        | ErrorCode::LoginStateInvalid
        | ErrorCode::IdTokenInvalid
        | ErrorCode::AccessTokenInvalid
        | ErrorCode::PortalTokenInvalid
        | ErrorCode::PortalUserNotLinked
        | ErrorCode::DirectorySyncFailed
        // Plan 24: connecting a PC (never a merge's).
        | ErrorCode::DeviceCodeInvalid
        | ErrorCode::DeviceTokenRotationRefused
        | ErrorCode::DeviceTokenReuseDetected
        | ErrorCode::DeviceApprovalNeedsConfirmation
        | ErrorCode::OrgClaimsInvalid
        | ErrorCode::OrgBindingInvalid
        | ErrorCode::OrgUnitNotInMaster
        | ErrorCode::OrgBindingRoleAboveCap
        | ErrorCode::PortalWidgetSettingInvalid
        | ErrorCode::ClientBinaryNotFound
        | ErrorCode::ClientDistributionInvalid
        | ErrorCode::ClientInstallerUnavailable
        | ErrorCode::LoginNotPermitted
        | ErrorCode::IdentityLinkConflict
        | ErrorCode::IdentityProviderUnavailable
        | ErrorCode::CsrfRejected
        | ErrorCode::LogoutTokenInvalid
        | ErrorCode::LoginNotConfigured
        | ErrorCode::ServiceAccountTokenExpiring
        | ErrorCode::ActAsAssertionInvalid
        | ErrorCode::ActAsTargetInvalid
        | ErrorCode::ProtectedRefForcePush
        | ErrorCode::ProtectedRefPushNotAllowed
        | ErrorCode::ProtectedRefDirectPushForbidden
        | ErrorCode::ProtectedRefDeletion
        | ErrorCode::ReservedRefNamespace
        | ErrorCode::AmbiguousRefName
        | ErrorCode::PushRecordFailed
        | ErrorCode::GitRequestTooLarge
        | ErrorCode::GitProtocolInvalid
        | ErrorCode::GitClientDisconnected
        | ErrorCode::PushCommitsIncomplete
        | ErrorCode::RouteNotFound
        | ErrorCode::RequestTimeout
        | ErrorCode::ServerBindFailed
        | ErrorCode::MethodNotAllowed
        | ErrorCode::RouteRegistryInvalid
        | ErrorCode::ReadinessTimeout
        | ErrorCode::RequestInvalid
        | ErrorCode::RequestTooLarge
        | ErrorCode::RateLimited
        | ErrorCode::SmartHttpServiceUnsupported
        | ErrorCode::ServerBusy
        | ErrorCode::ServeFailed
        | ErrorCode::SignalHandlerUnavailable
        | ErrorCode::AcceptFailed
        | ErrorCode::BackupFailed
        | ErrorCode::RestoreVerificationFailed
        | ErrorCode::MigrationFailed
        | ErrorCode::SchemaIncompatible
        | ErrorCode::OutboxSequencerLag
        | ErrorCode::JobDeadLettered
        | ErrorCode::JobLeaseExpired
        | ErrorCode::JobQueueBacklog
        | ErrorCode::NotifyQueueBacklog
        | ErrorCode::WakeupMissed
        | ErrorCode::MembershipDataInvalid
        | ErrorCode::CredentialDataInvalid
        | ErrorCode::ProtectedRefDataInvalid
        | ErrorCode::SubscriberLag
        | ErrorCode::AppendOnlyViolation
        | ErrorCode::ChangeRejected
        | ErrorCode::AuditSealMismatch
        | ErrorCode::AuditMissing
        | ErrorCode::AuditSealBacklog
        | ErrorCode::NamespaceDataInvalid
        | ErrorCode::CliUsageInvalid
        | ErrorCode::CliNotLoggedIn
        | ErrorCode::CliServerUnreachable
        | ErrorCode::CliResponseInvalid
        | ErrorCode::CliConfigInvalid
        | ErrorCode::CliCredentialStoreFailed
        | ErrorCode::CliOutputFailed
        | ErrorCode::CliWaitTimedOut
        | ErrorCode::CliInputFailed
        | ErrorCode::CliSetupFailed
        | ErrorCode::CliTokenRotationFailed
        | ErrorCode::CliProjectNotInferred
        | ErrorCode::CliRemoteOtherServer
        | ErrorCode::CliRemoteNotAProject
        | ErrorCode::CliMcpRegistrationFailed
        | ErrorCode::CliAgentTokenRequired
        | ErrorCode::CliKanflowNotLinked
        | ErrorCode::CliDoctorProblemsFound
        | ErrorCode::CliPublishTargetMissing
        | ErrorCode::CliSelfInstallFailed
        | ErrorCode::PartTagMoved
        | ErrorCode::PartAuthoringRepoUnavailable
        | ErrorCode::PartAuthoringPublishIncomplete
        | ErrorCode::PartAuthoringLimitReached
        | ErrorCode::InstallTargetConflict
        | ErrorCode::AgentModelVersionConflict
        | ErrorCode::AgentModelLimitReached
        | ErrorCode::CommunityPartsDisabled
        | ErrorCode::DuplicateOpenMergeRequest
        | ErrorCode::PurgePreconditionFailed
        | ErrorCode::MergeabilityNotChecked
        | ErrorCode::DiscussionPositionInvalid
        | ErrorCode::DiscussionLimitReached
        | ErrorCode::MergeRequestConflict
        | ErrorCode::MergeBlocked
        // M4 C7: a stale required check is a decision like MergeBlocked.
        | ErrorCode::RequiredCheckStale
        | ErrorCode::HeadChanged
        | ErrorCode::MergeMethodNotAllowed
        | ErrorCode::MergeInProgress
        | ErrorCode::MergeIdentityInvalid
        | ErrorCode::SelfApprovalRefused
        | ErrorCode::CodeownersInvalid
        | ErrorCode::ApprovalLimitReached
        | ErrorCode::ApprovalPersonAlreadyApproved
        | ErrorCode::ApprovalDelegationInactive
        | ErrorCode::DeployApproverNotListed
        | ErrorCode::RequiredCheckNamespaceNotAllowed
        | ErrorCode::MergeSettingsChanged
        | ErrorCode::IntegrationLimitReached
        | ErrorCode::BindingConflict
        | ErrorCode::IntegrationDisabled
        | ErrorCode::WorkItemProjectNotBound
        | ErrorCode::WorkItemLinkLimitReached
        // M3 I1c: the feed's codes never reach the merge job.
        | ErrorCode::FeedCursorExpired
        | ErrorCode::FeedCursorInvalid
        | ErrorCode::FeedConsumerLag
        | ErrorCode::FeedEpochChanged
        // M3 I2: the webhook codes never reach the merge job.
        | ErrorCode::WebhookDeadLettered
        | ErrorCode::WebhookTargetForbidden
        | ErrorCode::PushMirrorFailed
        | ErrorCode::PushMirrorLagging
        | ErrorCode::PushMirrorTargetInvalid
        | ErrorCode::WebhookDisabled
        | ErrorCode::WebhookAttemptFailed
        | ErrorCode::PortalNewsAttemptFailed
        | ErrorCode::PortalNewsUndeliverable
        | ErrorCode::PortalServiceTokenUnavailable
        | ErrorCode::OrgMasterUnreachable
        | ErrorCode::OrgMasterRefused
        | ErrorCode::OrgMasterInvalid
        | ErrorCode::OrgMasterStale
        | ErrorCode::ApprovalRuleChanged
        | ErrorCode::MergeRuleChanged
        // M3 C1: a stored run this build cannot read stays unreadable;
        // a report's own codes never reach the job.
        | ErrorCode::CheckRunDataInvalid
        | ErrorCode::CheckPayloadInvalid
        | ErrorCode::CheckRunLimitReached
        // M3 X6: the conflict scan's own code never reaches a merge.
        | ErrorCode::ConflictPredictionIncomplete
        // M3 O3: the maintenance job's own codes never reach a merge.
        | ErrorCode::RepositoryMaintenanceFailed
        | ErrorCode::RepositoryCorrupt
        | ErrorCode::RepositoryRefLockStale
        // M3 X8: the push checks run in a push's hook, never in a merge.
        | ErrorCode::PushBlobTooLarge
        | ErrorCode::PushSecretDetected
        | ErrorCode::PushCheckFailed
        | ErrorCode::PushCheckIncomplete
        // Plan 17 P17-5: an improvement-draft push's paths, never a merge.
        | ErrorCode::PushProtectedPath
        // E1: the simple editor's commit is a request, never a merge.
        | ErrorCode::FileCommitConflict
        | ErrorCode::FileCommitPathInvalid
        | ErrorCode::FileCommitTooLarge
        | ErrorCode::FileCommitNotText
        | ErrorCode::FileCommitUnchanged
        // 2026-11-12: the history import is the operator CLI's and a push's.
        | ErrorCode::HistoryImportRefused
        | ErrorCode::HistoryImportRecordFailed
        | ErrorCode::SshCommandRefused
        | ErrorCode::SshProtocolV2Required
        | ErrorCode::SshConnectionRefused
        | ErrorCode::SshTransportFailed
        // M4 C10: a revert's own outcomes, never a merge's.
        | ErrorCode::RevertRefused
        | ErrorCode::RevertConflict
        // M3 N1: the mail job's own code never reaches a merge.
        | ErrorCode::SmtpUnavailable
        // Plan 16 A1: agent parts are verified by gstn (and, from A5/A7,
        // the marketplace and forge/agent-lock), never by a merge run.
        | ErrorCode::PartManifestInvalid
        | ErrorCode::PartSignatureInvalid
        | ErrorCode::SigningKeyUnavailable
        | ErrorCode::SigningKeyFileInvalid
        | ErrorCode::PartCapabilityUndeclared
        | ErrorCode::AgentLockMismatch
        | ErrorCode::McpEndpointNotAllowed
        // Plan 16 A4: the marketplace's refusals (publish, lesson
        // injection), never a merge run's.
        | ErrorCode::PublishSelfApproval
        | ErrorCode::LessonNotConfirmed
        // Plan 16 A7: the builder's refusals, never a merge run's.
        | ErrorCode::SelectionUnresolved
        // Plan 16 A5: the publish / promote / revoke routes' refusals.
        | ErrorCode::PartChecksNotGreen
        // Plan 16 A5b: the server-decided hook test, a publish refusal.
        | ErrorCode::PartHookTestNotPassed
        // Plan 16 B1: the community tier's limits, a publish / build refusal.
        | ErrorCode::CommunityCapabilityNotAllowed
        | ErrorCode::PartVersionRevoked
        | ErrorCode::PartVersionExists
        // Plan 16 A9: the update job's refusals, never a merge run's.
        | ErrorCode::AgentUpdateNotNeeded
        | ErrorCode::AgentUpdateNotOpened
        // Plan 21 E1: edge releases are linted and verified by forge-edge
        // (`gstn edge release verify` only), never by a merge.
        | ErrorCode::EdgeReleaseDefinitionInvalid
        | ErrorCode::EdgeManifestInvalid
        | ErrorCode::EdgeSigningKeyUnavailable
        | ErrorCode::EdgeSignatureInvalid => false,
        // Plan 21 E1b: retired with the rollout waves and windows; nothing
        // raises it, the variant stays because codes are never deleted.
        #[allow(deprecated)]
        ErrorCode::EdgeRolloutPolicyInvalid => false,
    }
}

impl JobHandler for MergeHandler {
    fn kind(&self) -> JobKind {
        self.kind.clone() // clone: the runner keys its map by an owned kind
    }

    fn run(&self, job: ClaimedJob) -> JobFuture {
        let merger = Arc::clone(&self.merger);
        Box::pin(async move {
            let merge_id = merge_payload(&job.payload).map_err(JobFailure::permanent)?;
            let Err(e) = merger.execute(merge_id).await else {
                return Ok(());
            };
            let last = job.lease.attempt >= job.max_attempts;
            if retryable(&e) && !last {
                return Err(JobFailure::retry(e));
            }
            // Failed for good: never leave an attempt that never moved a ref
            // live (an `executing` one is the reconciliation's).
            if let Err(cleanup) = merger.give_up(merge_id, &e).await {
                telemetry::log_failure(
                    &cleanup
                        .with_context("operation", "merge_give_up")
                        .with_context("merge_id", merge_id),
                    &job.request_id(),
                );
            }
            Err(if retryable(&e) {
                JobFailure::retry(e)
            } else {
                JobFailure::permanent(e)
            })
        })
    }
}

/// The two supervised tasks; [`MergeTasks::stop`] ends them.
pub(crate) struct MergeTasks {
    stop: watch::Sender<bool>,
    supervisors: Vec<(&'static str, JoinHandle<()>)>,
}

impl MergeTasks {
    /// Ask both tasks to stop and wait at most `wait` for each supervisor:
    /// a supervisor that panicked, or did not end in time, is logged once.
    pub(crate) async fn stop(self, wait: Duration) {
        // No receiver left means every task already ended.
        let _ = self.stop.send(true);
        for (task, handle) in self.supervisors {
            match tokio::time::timeout(wait, handle).await {
                Ok(Ok(())) => {}
                Ok(Err(join)) => log_exit(task, Some(&join), "merge_supervisor_exited"),
                Err(_) => telemetry::log_failure(
                    &ForgeError::new(ErrorCode::ServeFailed)
                        .with_context("operation", "merge_task_pending")
                        .with_context("task", task)
                        .with_context("wait_ms", wait.as_millis()),
                    &RequestId::generate(),
                ),
            }
        }
    }
}

/// `FG-SYS-0005` ServeFailed for a task (or its supervisor) that ended
/// unexpectedly; `join` tells a panic from a cancellation.
fn log_exit(task: &'static str, join: Option<&JoinError>, operation: &'static str) {
    telemetry::log_failure(
        &ForgeError::new(ErrorCode::ServeFailed)
            .with_context("operation", operation)
            .with_context("task", task)
            .with_context("panicked", join.is_some_and(JoinError::is_panic))
            .with_context("cancelled", join.is_some_and(JoinError::is_cancelled)),
        &RequestId::generate(),
    );
}

/// Run what `start` spawns until `stop`; start it again (after a backoff)
/// whenever it ends while not stopping — each exit logged once.
pub(crate) async fn supervise<F>(
    task: &'static str,
    mut stop: watch::Receiver<bool>,
    (min, max): (Duration, Duration),
    start: F,
) where
    F: Fn(watch::Receiver<bool>) -> JoinHandle<()>,
{
    let mut delay = min;
    loop {
        if *stop.borrow() {
            return;
        }
        let began = tokio::time::Instant::now();
        let ended = start(stop.clone()).await; // clone: the task waits on its own receiver
        if *stop.borrow() {
            if let Err(join) = &ended {
                log_exit(task, Some(join), "merge_task_exited");
            }
            return;
        }
        log_exit(task, ended.as_ref().err(), "merge_task_exited");
        if began.elapsed() >= HEALTHY_RUN {
            delay = min;
        }
        tokio::select! {
            () = tokio::time::sleep(delay) => {}
            changed = stop.changed() => {
                if changed.is_err() {
                    return;
                }
            }
        }
        delay = delay.saturating_mul(2).min(max);
    }
}

/// Start the merge runner and the reconciliation under their supervisors.
pub(crate) fn spawn(db: &Db, merger: Arc<Merger>) -> Result<MergeTasks, ForgeError> {
    merger.timeouts().check()?;
    let mut runner = JobRunner::new(db.clone(), WorkerId::generate()); // clone: pool handles
    runner.register(Arc::new(MergeHandler::new(Arc::clone(&merger))?))?;
    tracing::info!(
        worker_id = runner.worker_id().as_str(),
        kind = MERGE_JOB,
        "forge.serve.merge_runner_started"
    );
    let runner = Arc::new(runner);
    let (stop, stopped) = watch::channel(false);
    let backoff = (BACKOFF_MIN, BACKOFF_MAX);
    let run_jobs = tokio::spawn(supervise(
        "merge_runner",
        stopped.clone(), // clone: the supervisor's own receiver
        backoff,
        move |s| tokio::spawn(run_jobs(Arc::clone(&runner), s)),
    ));
    let reconcile = tokio::spawn(supervise("merge_reconcile", stopped, backoff, move |s| {
        tokio::spawn(reconcile_loop(Arc::clone(&merger), s))
    }));
    Ok(MergeTasks {
        stop,
        supervisors: vec![("merge_runner", run_jobs), ("merge_reconcile", reconcile)],
    })
}

/// Wait `period`; `false` when `stop` turned true (or serve is gone) first.
async fn wait_or_stop(stop: &mut watch::Receiver<bool>, period: Duration) -> bool {
    tokio::select! {
        () = tokio::time::sleep(period) => true,
        _ = stop.wait_for(|s| *s) => false,
    }
}

/// A streak of failures, logged once at its start and then at most every
/// [`LOG_EVERY`] with its count; the backoff doubles from [`BACKOFF_MIN`]
/// to [`BACKOFF_MAX`].
#[derive(Default)]
struct Streak {
    count: u64,
    logged_at: Option<tokio::time::Instant>,
}

impl Streak {
    fn fail(&mut self, e: ForgeError, operation: &'static str) -> Duration {
        self.count += 1;
        let due = self.logged_at.is_none_or(|at| at.elapsed() >= LOG_EVERY);
        if due {
            telemetry::log_failure(
                &e.with_context("operation", operation)
                    .with_context("streak", self.count),
                &RequestId::generate(),
            );
            self.logged_at = Some(tokio::time::Instant::now());
        }
        let shift = u32::try_from(self.count.saturating_sub(1).min(5)).unwrap_or(5);
        BACKOFF_MIN.saturating_mul(1 << shift).min(BACKOFF_MAX)
    }

    fn reset(&mut self) {
        *self = Self::default();
    }
}

async fn run_jobs(runner: Arc<JobRunner>, mut stop: watch::Receiver<bool>) {
    let mut streak = Streak::default();
    loop {
        if *stop.borrow() {
            break;
        }
        let mut job_stop = stop.clone(); // clone: the run waits on its own receiver
        let stopping = async move {
            let closed = job_stop.wait_for(|s| *s).await.is_err();
            if closed {
                std::future::pending::<()>().await;
            }
        };
        let wait = match runner.run_once_until(stopping, SHUTDOWN_GRACE).await {
            Ok(Some(_)) => {
                streak.reset();
                continue;
            }
            // Plan 18 S2: idle, the runner waits for `NOTIFY forge_jobs`
            // (a merge was requested) or its safety-net period.
            Ok(None) if runner.waits_on_wake() => {
                streak.reset();
                match crate::worker::jobs::wait_for_work(&runner, &mut stop).await {
                    Ok(true) => continue,
                    Ok(false) => break,
                    Err(e) => streak.fail(e, "merge_runner_wait"),
                }
            }
            Ok(None) => {
                streak.reset();
                POLL_PERIOD
            }
            Err(e) => streak.fail(e, "merge_runner_claim"),
        };
        if !wait_or_stop(&mut stop, wait).await {
            break;
        }
    }
    tracing::info!("forge.serve.merge_runner_stopped");
}

async fn reconcile_loop(merger: Arc<Merger>, mut stop: watch::Receiver<bool>) {
    let mut streak = Streak::default();
    loop {
        if *stop.borrow() {
            break;
        }
        let rid = RequestId::generate();
        let pass = tokio::time::timeout(PASS_TIMEOUT, merger.reconcile(&rid));
        let mut pass_stop = stop.clone(); // clone: the pass waits on its own receiver
        tokio::select! {
            done = pass => match done {
                Ok(Ok(report)) => {
                    streak.reset();
                    // The liveness heartbeat (info, once a minute; review
                    // round 2). doctor `review.merges` is the other signal.
                    tracing::info!(
                        request_id = %rid,
                        looked = report.looked,
                        applied = report.applied,
                        superseded = report.superseded,
                        failed = report.failed,
                        skipped = report.skipped,
                        "forge.serve.merge_reconcile_pass"
                    );
                }
                Ok(Err(e)) => {
                    streak.fail(e, "merge_reconcile");
                }
                Err(_) => {
                    streak.fail(
                        ForgeError::new(ErrorCode::ServeFailed)
                            .with_context("reason", "reconcile_pass_timeout")
                            .with_context("timeout_ms", PASS_TIMEOUT.as_millis()),
                        "merge_reconcile",
                    );
                }
            },
            _ = pass_stop.wait_for(|s| *s) => break,
        }
        if !wait_or_stop(&mut stop, RECONCILE_PERIOD).await {
            break;
        }
    }
    tracing::info!("forge.serve.merge_reconcile_stopped");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn failures_that_can_pass_later_are_retried_and_decisions_are_not() {
        for code in [
            ErrorCode::GitTimeout,
            ErrorCode::DbQueryFailed,
            ErrorCode::MergeExecutionFailed,
        ] {
            assert!(retryable(&ForgeError::new(code)), "{code:?}");
        }
        for code in [
            ErrorCode::Internal,
            ErrorCode::NotFound,
            ErrorCode::MergeBlocked,
            ErrorCode::Forbidden,
        ] {
            assert!(!retryable(&ForgeError::new(code)), "{code:?}");
        }
    }

    /// A task that panics, or returns while serve is not stopping, is
    /// started again (after the backoff); a stop ends the supervisor.
    #[tokio::test]
    async fn the_supervisor_restarts_a_task_that_panics_or_returns() {
        let starts = Arc::new(AtomicUsize::new(0));
        let (stop, stopped) = watch::channel(false);
        let counted = Arc::clone(&starts);
        let supervisor = tokio::spawn(supervise(
            "test_task",
            stopped,
            (Duration::from_millis(1), Duration::from_millis(2)),
            move |mut s| {
                let n = counted.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    match n {
                        0 => panic!("a task that panics"),
                        1 => {}
                        _ => {
                            let _stopped = s.wait_for(|v| *v).await;
                        }
                    }
                })
            },
        ));
        tokio::time::timeout(Duration::from_secs(5), async {
            while starts.load(Ordering::SeqCst) < 3 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("started three times");
        stop.send(true).expect("stop");
        tokio::time::timeout(Duration::from_secs(5), supervisor)
            .await
            .expect("the supervisor ends on stop")
            .expect("no panic escapes the supervisor");
        assert_eq!(starts.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn a_failure_streak_backs_off_and_caps() {
        let mut s = Streak::default();
        let waits: Vec<Duration> = (0..8)
            .map(|_| s.fail(ForgeError::new(ErrorCode::DbUnavailable), "test"))
            .collect();
        assert_eq!(waits[0], Duration::from_secs(1));
        assert_eq!(waits[1], Duration::from_secs(2));
        assert_eq!(waits.last().copied(), Some(BACKOFF_MAX));
        s.reset();
        assert_eq!(s.count, 0);
    }
}
