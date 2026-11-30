//! Whether a merge request can be merged (M3 R2, ADR-0024 §3): the body of
//! the job `merge_request.mergeability` (`forge worker` runs it), its
//! end-of-life path, and the version job's request after a version.
//!
//! 1. [`forge_db::review::begin_check`]: a run whose `check_seq` is no
//!    longer the latest stops (`superseded`, nothing written — the newer
//!    job decides); a closed or merged merge request is not checked;
//!    otherwise the status is `checking`.
//! 2. With forge-git, against the merge request's RECORDED head (the last
//!    version, also when the source branch was deleted since — its hidden
//!    ref keeps it) and the target branch's current tip:
//!    - no version yet → `check_failed reason=no_version`;
//!    - the target branch is gone → `check_failed reason=target_missing`;
//!    - no common history (`merge-base` exit 1) → `check_failed
//!      reason=unrelated_histories` (never "mergeable");
//!    - `merge-tree --write-tree`: clean → `can_be_merged`, conflict (or an
//!      output past its cap) → `cannot_be_merged reason=conflict` with the
//!      paths (at most [`MAX_STORED_FILES`] and [`MAX_STORED_BYTES`];
//!      `conflicts_truncated` beyond).
//! 3. [`forge_db::review::record_check`] stores it while the seq is still
//!    the latest, the merge request open and its head the one checked; a
//!    can ⇄ cannot flip writes `merge_request.conflict_*`.
//! 4. M4 C7 (plan 04 M-1, ADR-0024 Amendment 2026-11-11), when stored:
//!    a clean merge becomes the merge result — the commit of the trial
//!    merge's tree with the parents (target tip, head), written once per
//!    (head, target tip) pair (an earlier run's row is reused, no second
//!    commit, while its commit exists — a pruned one is written again and
//!    replaces it in the row, with a pipeline on it), stored in
//!    `merge_result_refs` ([`forge_db::review::record_merge_result`]) —
//!    plan 18 S5: with the merge request pipeline on it only when it is
//!    the head's first merge result (a new head), not when only the
//!    target moved, unless [`Mergeability::with_pipeline_on_target_move`]
//!    or the job carries a person's ask ([`check_asked`]) — and
//!    `refs/merge-requests/<iid>/merge` pointed at it. A conflict (or no
//!    target, unrelated histories, no version) deletes the ref: no merge
//!    result. A git failure leaves the ref as it is (the stored status
//!    already blocks the merge). The ref moves only while this run's seq is
//!    still the latest (a newer run owns it otherwise), decided and written
//!    under the merge request's refs lock (`lock_version_refs`), so two
//!    runs never interleave between the two. A failure here is
//!    the job's (retried; the status is already stored, and a missing merge
//!    result never makes a check count).
//!
//! A git failure (`FG-GIT-0002` timeout, `0004` busy, `0003` process) is
//! stored as `check_failed` with `reason=git_timeout|git_busy|git_failed`
//! and returned: the worker logs it once with its code and retries with
//! backoff. A run that fails for good ([`fail`]: a permanent failure or
//! the last attempt) ends its request as `check_failed reason=job_failed`
//! and logs `FG-REVIEW-0003`; a run that never returns (timeout, crash) is
//! ended by the worker's sweep (`reap_stale_checks`, `job_stale`). A
//! decision is logged once at info, an undecided result at warn
//! (`forge.review.mergeability_checked`, with the stored — capped — paths
//! and the full count).
//!
//! Plan 18 S4 (ADR-0037 (c)): with [`Mergeability::with_paths`] a decided
//! result is stored with the head's changed-path set (forge-core
//! `merge_paths`: `diff-tree --no-renames` of merge base → head and, for a
//! clean result, target tip → merged tree), in the same statement as the
//! result — so a stored set is always the checked head's. A landing that
//! says what it changed then carries the result forward to the new tip
//! where the two sets cannot interact (forge-db `mergeability::paths`),
//! instead of a check per open merge request. A set that cannot be read is
//! never the check's failure: the result is stored without one (warn,
//! `forge.review.mergeability_paths_unread`) and is checked again on every
//! landing; an incomplete one (too many paths, a `.gitattributes`, a
//! symlink or submodule, a path that is no UTF-8) is stored as incomplete
//! (info, `forge.review.mergeability_paths_incomplete`) with the same
//! effect.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use forge_core::merge_paths::{Incomplete, PathSet};
use forge_core::{CheckReason, MergeabilityStatus, ObjectId, RefName, RepoId, RequestId};
use forge_db::change::{Actor, ChangeContext};
use forge_db::review::{
    self, CheckResult, CheckStart, MergeRequestPipeline, MergeabilityRequest, Recorded, RefsLock,
};
use forge_db::Db;
use forge_errors::{ErrorCode, ForgeError};
use forge_git::merge_result::MergeRefChange;
use forge_git::mergeability::{MergeBases, MergeTree, MergeTreeLimits};
use forge_git::{Git, RefSnapshot, StorageRoot};

use crate::versions::ACTOR_LABEL;

pub(crate) use crate::after_version::after_version;

/// Conflicted paths stored at most (the log line carries the count).
pub const MAX_STORED_FILES: usize = 100;
/// Bytes of stored paths at most (one path is cut to fit, never stored
/// half; the table's CHECK allows 64 KiB).
pub const MAX_STORED_BYTES: usize = 16 * 1024;
/// The pipeline definition the merge request pipeline reads
/// (`forge_pipelines::CI_FILE`; forge-review does not depend on
/// forge-pipelines).
const CI_DEFINITION: &str = ".forge-ci.yml";
/// The ref read and `merge-base` of a check.
const READ_TIMEOUT: Duration = Duration::from_secs(10);
/// The merge result's `commit-tree` and its ref update (M4 C7).
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// One listing of the head's changed paths (plan 18 S4). Short: a listing
/// that does not finish only costs the carry-forward, never the check.
const PATHS_TIMEOUT: Duration = Duration::from_secs(5);

/// The time a git step under the refs lock may take: [`WRITE_TIMEOUT`],
/// cut to what is left of the lock's hold.
fn left(lock: &RefsLock) -> Duration {
    lock.deadline()
        .saturating_duration_since(tokio::time::Instant::now())
        .min(WRITE_TIMEOUT)
}

/// Where the check runs: git, the storage, the trial merge's limits.
#[derive(Clone)]
pub struct Mergeability {
    git: Git,
    storage: StorageRoot,
    limits: MergeTreeLimits,
    /// Plan 18 S4: the most paths a stored set may list
    /// (`review.paths_max`); `None`: no set is read or stored
    /// (`review.path_filter = false`, or not configured).
    paths_max: Option<usize>,
    /// Plan 18 S5: `ci.mr_pipeline_on_target_move` — a merge result
    /// written because the target moved gets its own pipeline (`false`,
    /// the default: only a new head's first merge result does).
    pipeline_on_target_move: bool,
    /// Plan 18 S6 (ADR-0037 (f)): before a clean result's merge request
    /// pipeline is enqueued, look whether the merged tree has a
    /// `.forge-ci.yml` at all (one `ls-tree`); without one no pipeline job
    /// is enqueued (it would write nothing). A person's ask is never
    /// looked at: its job runs and says `no_definition` itself.
    ci_definition_probe: bool,
    /// ADR-0037 Amendment 2026-11-30 j: the probe asks this browser's
    /// long-lived `cat-file` process first (no git started); `None`, or
    /// an answer it cannot give: `ls-tree`. Amendment k: the changed-path
    /// diffs too (`prime_raw_diff`; else `diff-tree`).
    probe_browser: Option<forge_git::browse::Browser>,
}

impl std::fmt::Debug for Mergeability {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mergeability")
            .field("limits", &self.limits)
            .field("pipeline_on_target_move", &self.pipeline_on_target_move)
            .field("ci_definition_probe", &self.ci_definition_probe)
            .finish_non_exhaustive()
    }
}

/// What a run did (the job's log line).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckReport {
    /// `checked`, `superseded`, `not_open` or `gone`.
    pub outcome: &'static str,
    pub status: Option<MergeabilityStatus>,
    pub reason: Option<CheckReason>,
    pub flip: Option<forge_core::EventType>,
    /// M4 C7: the merge result of the checked pair (`None`: not clean, or
    /// not stored).
    pub merge_result: Option<ObjectId>,
    /// M4 C7: what happened to `refs/merge-requests/<iid>/merge`
    /// (`None`: not touched).
    pub merge_ref: Option<MergeRefChange>,
}

impl CheckReport {
    fn skipped(outcome: &'static str) -> Self {
        Self {
            outcome,
            status: None,
            reason: None,
            flip: None,
            merge_result: None,
            merge_ref: None,
        }
    }
}

/// The stored paths of a conflict: at most [`MAX_STORED_FILES`] and
/// [`MAX_STORED_BYTES`]; `true` when some were left out.
pub fn stored_files(files: &[String]) -> (Vec<String>, bool) {
    let mut kept = Vec::new();
    let mut bytes = 0usize;
    for f in files {
        if kept.len() >= MAX_STORED_FILES || bytes + f.len() > MAX_STORED_BYTES {
            return (kept, true);
        }
        bytes += f.len();
        kept.push(f.clone()); // clone: the stored list owns its paths
    }
    (kept, false)
}

/// The reason a git failure is stored with.
pub fn git_reason(e: &ForgeError) -> CheckReason {
    let code = e.code();
    if code == ErrorCode::GitTimeout {
        CheckReason::GitTimeout
    } else if code == ErrorCode::GitBusy {
        CheckReason::GitBusy
    } else {
        CheckReason::GitFailed
    }
}

/// What the git part decided (with how many paths git listed in all), or
/// the git failure.
enum Computed {
    /// `tree`: the clean trial merge's tree (M4 C7: the merge result's).
    Done {
        result: CheckResult,
        files: usize,
        tree: Option<ObjectId>,
    },
    Failed(CheckResult, ForgeError),
}

fn failed(reason: CheckReason, head: Option<&ObjectId>, target: Option<&ObjectId>) -> CheckResult {
    CheckResult {
        status: MergeabilityStatus::CheckFailed,
        reason: Some(reason),
        head: head.cloned(),     // clone: the result owns its ids
        target: target.cloned(), // clone: as above
        conflicts: Vec::new(),
        conflicts_truncated: false,
        // Nothing decided: nothing a landing could carry forward.
        paths: None,
    }
}

fn done(result: CheckResult) -> Computed {
    Computed::Done {
        result,
        files: 0,
        tree: None,
    }
}

impl Mergeability {
    pub fn new(git: Git, storage: StorageRoot) -> Self {
        Self {
            git,
            storage,
            limits: MergeTreeLimits::default(),
            paths_max: None,
            pipeline_on_target_move: false,
            ci_definition_probe: false,
            probe_browser: None,
        }
    }

    /// ADR-0037 Amendment 2026-11-30 j: the `.forge-ci.yml` probe reads
    /// the merged tree through `browser`'s long-lived `cat-file` process
    /// when it can (the same answer as `ls-tree`, which it falls back to).
    #[must_use]
    pub fn with_probe_browser(mut self, browser: forge_git::browse::Browser) -> Self {
        self.probe_browser = Some(browser);
        self
    }

    /// Plan 18 S6: look for the merged tree's `.forge-ci.yml` before the
    /// merge request pipeline is enqueued (`forge worker` turns it on).
    #[must_use]
    pub fn with_ci_definition_probe(mut self, on: bool) -> Self {
        self.ci_definition_probe = on;
        self
    }

    /// Other trial-merge limits (tests).
    #[must_use]
    pub fn with_limits(mut self, limits: MergeTreeLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Store the head's changed-path set with each decided result, at most
    /// `max` paths (plan 18 S4: `ReviewConfig::path_filter_max`). `None`
    /// (the default): no set — every landing checks the merge request
    /// again, as before the path filter.
    #[must_use]
    pub fn with_paths(mut self, max: Option<usize>) -> Self {
        self.paths_max = max;
        self
    }

    /// Plan 18 S5: `ci.mr_pipeline_on_target_move` (`CiConfig`). `true`
    /// restores a pipeline on every new merge result, a target move's too
    /// (`forge_db::review::MergeRequestPipeline::OnTargetMove`).
    #[must_use]
    pub fn with_pipeline_on_target_move(mut self, on: bool) -> Self {
        self.pipeline_on_target_move = on;
        self
    }

    /// When this run's merge result gets the merge request pipeline: a
    /// person's ask (the job's `"pipeline": true`) always; otherwise as
    /// configured.
    fn pipeline_policy(&self, asked: bool) -> MergeRequestPipeline {
        if asked {
            MergeRequestPipeline::Requested
        } else if self.pipeline_on_target_move {
            MergeRequestPipeline::OnTargetMove
        } else {
            MergeRequestPipeline::OnNewHead
        }
    }

    /// The changed-path set of `head` for a decided result (plan 18 S4):
    /// what the head changed since the merge base, and — for a clean
    /// result — what its merge changes on the target tip (`tree`: the
    /// trial merge's tree; a path the merge moved under a directory the
    /// target renamed shows up only there). `None`: unknown (the filter is
    /// off, or git failed — logged, never the check's failure): the merge
    /// request is checked again on every landing. An incomplete set (too
    /// many paths, a global or special path, bytes that are no UTF-8) is
    /// stored as incomplete, which is checked again as well — and so is
    /// the set of a head with `several` merge bases (a criss-cross
    /// history): the merge works from a virtual base, and the diff from
    /// one of the bases does not say what it changes.
    async fn head_paths(
        &self,
        repo: RepoId,
        (base, head, tip): (&ObjectId, &ObjectId, &ObjectId),
        (tree, several): (Option<&ObjectId>, bool),
        request_id: &RequestId,
    ) -> Option<PathSet> {
        let max = self.paths_max?;
        if several {
            tracing::info!(
                target: "forge_review",
                event = "forge.review.mergeability_paths_incomplete",
                request_id = %request_id,
                repo_id = repo.get(),
                head_sha = head.as_str(),
                paths_complete = false,
                paths = Incomplete::MergeBases.as_str(),
                "the head's path set is incomplete; the merge request is checked again on every landing"
            );
            return Some(PathSet::incomplete());
        }
        let mut entries = Vec::new();
        let merged = tree.map(|tree| (tip, tree));
        for (from, to) in std::iter::once((base, head)).chain(merged) {
            // ADR-0037 Amendment 2026-11-30 k: the diff built from the tree
            // objects through the long-lived `cat-file` (git's very bytes,
            // kept for this pair); not answered there, git is asked below.
            if let Some(browser) = &self.probe_browser {
                // Boxed: the walk's state stays off the caller's stack.
                Box::pin(browser.prime_raw_diff(&self.git, repo, (from, to), PATHS_TIMEOUT)).await;
            }
            let listed = self
                .git
                .changed_path_entries(&self.storage, repo, from, to, max, PATHS_TIMEOUT)
                .await;
            match listed {
                Ok(Ok(found)) => entries.extend(found),
                Ok(Err(why)) => {
                    tracing::info!(
                        target: "forge_review",
                        event = "forge.review.mergeability_paths_incomplete",
                        request_id = %request_id,
                        repo_id = repo.get(),
                        head_sha = head.as_str(),
                        paths_complete = false,
                        paths = why.as_str(),
                        "the head's path set is incomplete; the merge request is checked again on every landing"
                    );
                    return Some(PathSet::incomplete());
                }
                Err(e) => {
                    // Not the check's failure: the result is stored without
                    // a set, which only costs the carry-forward.
                    tracing::warn!(
                        target: "forge_review",
                        event = "forge.review.mergeability_paths_unread",
                        request_id = %request_id,
                        error_code = e.code().id(),
                        repo_id = repo.get(),
                        head_sha = head.as_str(),
                        "the head's changed paths could not be read; the merge request is checked again on every landing"
                    );
                    return None;
                }
            }
        }
        match PathSet::build(entries, max) {
            Ok(set) => Some(set),
            Err(why) => {
                tracing::info!(
                    target: "forge_review",
                    event = "forge.review.mergeability_paths_incomplete",
                    request_id = %request_id,
                    repo_id = repo.get(),
                    head_sha = head.as_str(),
                    paths_complete = false,
                    paths = why.as_str(),
                    "the head's path set is incomplete; the merge request is checked again on every landing"
                );
                Some(PathSet::incomplete())
            }
        }
    }

    /// The git part (module docs, step 2) for `head` against `target`.
    async fn compute(
        &self,
        repo: RepoId,
        head: Option<&ObjectId>,
        target: &RefName,
        known: Option<&RefSnapshot>,
        request_id: &RequestId,
    ) -> Computed {
        let Some(head) = head else {
            return done(failed(CheckReason::NoVersion, None, None));
        };
        // ADR-0037 Amendment 2026-11-29 d: the prepare job's snapshot (read
        // in this job, before it wrote anything) answers the target's tip.
        // The result is stored for the tip it was computed against, like
        // any check: a tip that moved since is a stale pair to every reader.
        let read = match known.and_then(|k| k.object(target)) {
            Some(tip) => Ok(tip),
            None => {
                self.git
                    .read_ref(&self.storage, repo, target, READ_TIMEOUT)
                    .await
            }
        };
        let tip = match read {
            Ok(tip) => tip,
            Err(e) => return Computed::Failed(failed(git_reason(&e), Some(head), None), e),
        };
        let Some(tip) = tip else {
            return done(failed(CheckReason::TargetMissing, Some(head), None));
        };
        // One call answers both questions: the best merge base, and
        // whether it is the only one (plan 18 S4: `head_paths`).
        let (base, several) = match self
            .git
            .merge_bases(&self.storage, repo, &tip, head, READ_TIMEOUT)
            .await
        {
            Ok(MergeBases {
                best: Some(base),
                several,
            }) => (base, several),
            Ok(MergeBases { best: None, .. }) => {
                return done(failed(
                    CheckReason::UnrelatedHistories,
                    Some(head),
                    Some(&tip),
                ));
            }
            Err(e) => {
                return Computed::Failed(failed(git_reason(&e), Some(head), Some(&tip)), e);
            }
        };
        match self
            .git
            .merge_tree(&self.storage, repo, &tip, head, self.limits)
            .await
        {
            Ok(MergeTree::Clean { tree }) => {
                let paths = self
                    .head_paths(
                        repo,
                        (&base, head, &tip),
                        (Some(&tree), several),
                        request_id,
                    )
                    .await;
                Computed::Done {
                    files: 0,
                    tree: Some(tree),
                    result: CheckResult {
                        status: MergeabilityStatus::CanBeMerged,
                        reason: None,
                        head: Some(head.clone()), // clone: the result owns its ids
                        target: Some(tip),
                        conflicts: Vec::new(),
                        conflicts_truncated: false,
                        paths,
                    },
                }
            }
            Ok(MergeTree::Conflicted {
                files,
                files_truncated,
            }) => {
                let (conflicts, cut) = stored_files(&files);
                let paths = self
                    .head_paths(repo, (&base, head, &tip), (None, several), request_id)
                    .await;
                Computed::Done {
                    tree: None,
                    files: files.len(),
                    result: CheckResult {
                        status: MergeabilityStatus::CannotBeMerged,
                        reason: Some(CheckReason::Conflict),
                        head: Some(head.clone()), // clone: as above
                        target: Some(tip),
                        conflicts,
                        conflicts_truncated: files_truncated || cut,
                        paths,
                    },
                }
            }
            Err(e) => Computed::Failed(failed(git_reason(&e), Some(head), Some(&tip)), e),
        }
    }
}

pub(crate) fn system(request_id: &RequestId) -> ChangeContext {
    let mut ctx = ChangeContext::new(Actor::System, request_id.clone()); // clone: the context owns it
    ctx.actor_label = Some(ACTOR_LABEL.to_owned());
    ctx
}

/// The mergeability job (module docs). Errors: forge-db's (`FG-DB-0001` /
/// `0002`), `FG-REPO-0016` for a repository not ready, and the git failure
/// after it was stored as `check_failed`; each is the job's failure (the
/// worker logs it once with the job's request id).
pub async fn check(
    db: &Db,
    checker: &Mergeability,
    request: MergeabilityRequest,
    request_id: &RequestId,
) -> Result<CheckReport, ForgeError> {
    check_asked(db, checker, request, false, request_id).await
}

/// [`check`] for a job that may carry a person's ask for the merge request
/// pipeline (plan 18 S5: `forge_db::review::pipeline_asked`, the job's
/// `"pipeline": true`): its merge result gets the pipeline even when only
/// the target moved, or when the row already existed.
pub async fn check_asked(
    db: &Db,
    checker: &Mergeability,
    request: MergeabilityRequest,
    pipeline_asked: bool,
    request_id: &RequestId,
) -> Result<CheckReport, ForgeError> {
    check_asked_known(db, checker, request, (pipeline_asked, None), request_id).await
}

/// [`check_asked`] whose target tip is answered by `known` when it covers
/// the target branch (the prepare job's snapshot, ADR-0037 Amendment
/// 2026-11-29 d); the merge ref is still read under its lock.
pub async fn check_asked_known(
    db: &Db,
    checker: &Mergeability,
    request: MergeabilityRequest,
    (pipeline_asked, known): (bool, Option<&RefSnapshot>),
    request_id: &RequestId,
) -> Result<CheckReport, ForgeError> {
    let started = Instant::now();
    let mr = request.merge_request;
    let seq = request.check_seq;
    let subject = match review::begin_check(db, mr, seq).await? {
        CheckStart::Superseded { .. } => return Ok(CheckReport::skipped("superseded")),
        CheckStart::NotOpen(None) => return Ok(CheckReport::skipped("gone")),
        CheckStart::NotOpen(Some(_)) => return Ok(CheckReport::skipped("not_open")),
        CheckStart::Check(subject) => subject,
    };
    let Some(target) = review::refresh_target(db, mr).await? else {
        return Ok(CheckReport::skipped("gone"));
    };
    if !target.repository_ready {
        return Err(ForgeError::new(ErrorCode::RepositoryNotReady)
            .with_context("repo_id", target.repository.get())
            .with_context("merge_request_id", mr.get()));
    }
    let computed = checker
        .compute(
            target.repository,
            subject.head.as_ref(),
            &subject.target_branch,
            known,
            request_id,
        )
        .await;
    let (result, files, tree, git_error) = match computed {
        Computed::Done {
            result,
            files,
            tree,
        } => (result, files, tree, None),
        Computed::Failed(result, e) => (result, 0, None, Some(e)),
    };
    let recorded = review::record_check(db, &system(request_id), mr, seq, &result).await;
    let recorded = match (recorded, git_error) {
        (Ok(_), Some(e)) => {
            return Err(e
                .with_context("merge_request_id", mr.get())
                .with_context("check_seq", seq)
                .with_context("stored", "check_failed"));
        }
        (Err(db_error), Some(e)) => {
            return Err(db_error.with_context("git_error", e.code().id()));
        }
        (Err(db_error), None) => return Err(db_error),
        (Ok(recorded), None) => recorded,
    };
    let (outcome, flip) = match recorded {
        Recorded::Superseded => ("superseded", None),
        Recorded::Stored { flip } => ("checked", flip),
    };
    let (merge_result, merge_ref) = if outcome == "checked" {
        // ADR-0037 Amendment 2026-11-30 j: the merge ref as the prepare
        // job's snapshot saw it (the swap is planned on it; git checks it).
        let seen = match forge_git::hidden_refs::merge_request_merge_ref(subject.iid) {
            Ok(name) => known.and_then(|k| k.object(&name)),
            Err(_) => None,
        };
        checker
            .merge_result(
                db,
                (target.repository, mr, subject.iid, seq),
                (&result, tree.as_ref(), seen),
                checker.pipeline_policy(pipeline_asked),
                request_id,
            )
            .await
            .map_err(|e| {
                e.with_context("merge_request_id", mr.get())
                    .with_context("check_seq", seq)
                    .with_context("stage", "merge_result")
            })?
    } else {
        (None, None)
    };
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let reason = result.reason.map(CheckReason::as_str);
    let head_sha = result.head.as_ref().map(ObjectId::as_str);
    let target_sha = result.target.as_ref().map(ObjectId::as_str);
    if result.status.is_decided() || outcome == "superseded" {
        tracing::info!(
            target: "forge_review",
            event = "forge.review.mergeability_checked",
            request_id = %request_id,
            merge_request_id = mr.get(),
            project_id = subject.project.get(),
            iid = subject.iid,
            check_seq = seq,
            outcome,
            status = result.status.as_str(),
            reason,
            head_sha,
            target_sha,
            conflict_files = files,
            conflicts_truncated = result.conflicts_truncated,
            files = ?result.conflicts,
            flip = flip.map(forge_core::EventType::as_str),
            duration_ms,
            "merge request mergeability checked"
        );
    } else {
        // Undecided (target missing, unrelated, no version): the merge is
        // blocked on it; say why at warn.
        tracing::warn!(
            target: "forge_review",
            event = "forge.review.mergeability_checked",
            request_id = %request_id,
            merge_request_id = mr.get(),
            project_id = subject.project.get(),
            iid = subject.iid,
            check_seq = seq,
            outcome,
            status = result.status.as_str(),
            reason,
            head_sha,
            target_sha,
            duration_ms,
            "merge request mergeability could not be decided"
        );
    }
    Ok(CheckReport {
        outcome,
        status: Some(result.status),
        reason: result.reason,
        flip,
        merge_result,
        merge_ref,
    })
}

/// Whether a stored result says "no merge result" (the ref is deleted): a
/// decision that is not clean, or no target / no history / no version. A
/// git failure is not (the ref is left as it is).
fn no_merge_result(result: &CheckResult) -> bool {
    match result.status {
        MergeabilityStatus::CannotBeMerged => true,
        MergeabilityStatus::CheckFailed => matches!(
            result.reason,
            Some(
                CheckReason::TargetMissing
                    | CheckReason::UnrelatedHistories
                    | CheckReason::NoVersion
            )
        ),
        MergeabilityStatus::CanBeMerged
        | MergeabilityStatus::Unchecked
        | MergeabilityStatus::Checking => false,
    }
}

impl Mergeability {
    /// Step 4 of the module docs for a stored `result` of request `seq`;
    /// the merge result and what happened to the ref. Runs under the merge
    /// request's refs lock (`forge_db::review::lock_version_refs`, the lock
    /// of every hidden ref of a merge request): "still the latest" and the
    /// ref write are one step, so a run that loses the race never moves the
    /// ref back to an older pair (review MEDIUM). A busy lock is
    /// `FG-DB-0002` (the job retries).
    async fn merge_result(
        &self,
        db: &Db,
        subject: (RepoId, forge_core::MergeRequestId, i64, i64),
        (result, tree, seen): (&CheckResult, Option<&ObjectId>, Option<Option<ObjectId>>),
        pipeline: MergeRequestPipeline,
        request_id: &RequestId,
    ) -> Result<(Option<ObjectId>, Option<MergeRefChange>), ForgeError> {
        let mut lock = review::lock_version_refs(db, subject.1).await?;
        let out = self
            .merge_result_locked(
                db,
                &mut lock,
                subject,
                (result, tree, seen),
                pipeline,
                request_id,
            )
            .await;
        lock.release().await;
        out
    }

    /// [`Self::merge_result`] under `lock`.
    async fn merge_result_locked(
        &self,
        db: &Db,
        lock: &mut RefsLock,
        (repo, mr, iid, seq): (RepoId, forge_core::MergeRequestId, i64, i64),
        (result, tree, seen): (&CheckResult, Option<&ObjectId>, Option<Option<ObjectId>>),
        pipeline: MergeRequestPipeline,
        request_id: &RequestId,
    ) -> Result<(Option<ObjectId>, Option<MergeRefChange>), ForgeError> {
        let clean = match (result.status, tree, &result.head, &result.target) {
            (MergeabilityStatus::CanBeMerged, Some(tree), Some(head), Some(tip)) => {
                Some((tree, head, tip))
            }
            _ => None,
        };
        let Some((tree, head, tip)) = clean else {
            if !no_merge_result(result) || !self.still_latest(db, mr, seq).await? {
                return Ok((None, None));
            }
            lock.alive().await?;
            let change = self
                .git
                .set_merge_result_ref_seen(&self.storage, repo, (iid, seen), None, left(lock))
                .await?;
            if let MergeRefChange::Deleted { from } = &change {
                tracing::info!(
                    target: "forge_review",
                    event = "forge.review.merge_result_removed",
                    request_id = %request_id,
                    merge_request_id = mr.get(),
                    iid,
                    check_seq = seq,
                    status = result.status.as_str(),
                    reason = result.reason.map(CheckReason::as_str),
                    previous_sha = from.as_str(),
                    "no merge result: the merge ref was deleted"
                );
            }
            return Ok((None, Some(change)));
        };
        let pipeline = self
            .definition_policy(lock, (repo, mr, seq), tree, pipeline, request_id)
            .await;
        // Once per pair: an earlier run's result is reused (no commit) —
        // while its commit exists (`gc` may have pruned it once the ref moved
        // on; then a fresh one replaces it in the row, review MEDIUM).
        let reused = review::merge_result_of(db, mr, head, tip).await?;
        let recorded = match reused {
            Some(sha)
                if self
                    .git
                    .merge_result_exists(&self.storage, repo, &sha, left(lock))
                    .await? =>
            {
                review::record_merge_result(db, request_id, mr, (head, tip), &sha, pipeline).await?
            }
            Some(pruned) => {
                let fresh = self
                    .git
                    .write_merge_result(&self.storage, repo, iid, (tree, tip, head), left(lock))
                    .await?;
                tracing::warn!(
                    target: "forge_review",
                    event = "forge.review.merge_result_rewritten",
                    request_id = %request_id,
                    merge_request_id = mr.get(),
                    iid,
                    check_seq = seq,
                    head_sha = head.as_str(),
                    target_sha = tip.as_str(),
                    pruned_sha = pruned.as_str(),
                    result_sha = fresh.as_str(),
                    "a stored merge result was pruned; wrote it again"
                );
                review::replace_merge_result(db, request_id, mr, (head, tip), (&pruned, &fresh))
                    .await?
            }
            None => {
                let written = self
                    .git
                    .write_merge_result(&self.storage, repo, iid, (tree, tip, head), left(lock))
                    .await?;
                review::record_merge_result(db, request_id, mr, (head, tip), &written, pipeline)
                    .await?
            }
        };
        let Some(recorded) = recorded else {
            return Ok((None, None));
        };
        if !self.still_latest(db, mr, seq).await? {
            // A newer run owns the ref; the row (and pipeline) stay valid
            // for their pair.
            return Ok((Some(recorded.result), None));
        }
        lock.alive().await?;
        let change = self
            .git
            .set_merge_result_ref_seen(
                &self.storage,
                repo,
                (iid, seen),
                Some(&recorded.result),
                left(lock),
            )
            .await?;
        if recorded.created || recorded.pipeline_enqueued || change != MergeRefChange::Unchanged {
            tracing::info!(
                target: "forge_review",
                event = "forge.review.merge_result_updated",
                request_id = %request_id,
                merge_request_id = mr.get(),
                iid,
                check_seq = seq,
                head_sha = head.as_str(),
                target_sha = tip.as_str(),
                result_sha = recorded.result.as_str(),
                created = recorded.created,
                pipeline_enqueued = recorded.pipeline_enqueued,
                pipeline = pipeline.as_str(),
                merge_ref = change.as_str(),
                "merge result written (refs/merge-requests/<iid>/merge)"
            );
        }
        Ok((Some(recorded.result), Some(change)))
    }

    /// Plan 18 S6: `pipeline`, or [`MergeRequestPipeline::NoDefinition`]
    /// when the probe is on and the merged `tree` has no `.forge-ci.yml`.
    /// A probe that fails costs only the saving: the policy stays (the
    /// pipeline job reads the file itself), and the failure is logged.
    async fn definition_policy(
        &self,
        lock: &RefsLock,
        (repo, mr, seq): (RepoId, forge_core::MergeRequestId, i64),
        tree: &ObjectId,
        pipeline: MergeRequestPipeline,
        request_id: &RequestId,
    ) -> MergeRequestPipeline {
        if !self.ci_definition_probe || pipeline == MergeRequestPipeline::Requested {
            return pipeline;
        }
        let kept = match &self.probe_browser {
            Some(b) => {
                b.root_entry_kept(repo, tree.as_str(), CI_DEFINITION, left(lock))
                    .await
            }
            None => None,
        };
        let found = match kept {
            Some(entry) => Ok(entry.is_some()),
            None => self
                .git
                .root_entry(&self.storage, repo, None, tree, CI_DEFINITION, left(lock))
                .await
                .map(|entry| entry.is_some()),
        };
        match found {
            Ok(false) => MergeRequestPipeline::NoDefinition,
            Ok(true) => pipeline,
            Err(e) => {
                tracing::warn!(
                    target: "forge_review",
                    event = "forge.review.ci_definition_unread",
                    request_id = %request_id,
                    error_code = e.code().id(),
                    merge_request_id = mr.get(),
                    check_seq = seq,
                    tree = tree.as_str(),
                    "the merged tree could not be looked at for .forge-ci.yml; the pipeline job decides"
                );
                pipeline
            }
        }
    }

    /// Whether `seq` is still `mr`'s latest request (the ref belongs to it).
    async fn still_latest(
        &self,
        db: &Db,
        mr: forge_core::MergeRequestId,
        seq: i64,
    ) -> Result<bool, ForgeError> {
        Ok(review::mergeability_written(db, mr)
            .await?
            .is_some_and(|s| s.check_seq == seq))
    }
}

/// What one [`prune_merge_results`] run did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PruneReport {
    /// Merge requests visited.
    pub visited: usize,
    /// Merge refs deleted.
    pub refs_deleted: usize,
    /// Rows removed.
    pub rows_removed: u64,
}

/// Merge requests pruned under one lock transaction with two git processes
/// (ADR-0037 Amendment 2026-11-30 h).
const PRUNE_CHUNK: usize = 32;

/// Prune the merge results of at most `limit` merge requests that are
/// closed or merged (review LOW, M4 C7; the worker's mergeability sweep):
/// under each one's refs lock, while it is still not open,
/// `refs/merge-requests/<iid>/merge` is deleted, then every row of
/// `merge_result_refs` no live pipeline needs
/// (`forge_db::review::prune_merge_results`; a pending or running pipeline
/// keeps its row, and its own `refs/pipelines/<id>/head` keeps the commit).
/// A reopened merge request is skipped (its next check reuses the rows).
///
/// ADR-0037 Amendment 2026-11-30 h: up to [`PRUNE_CHUNK`] merge requests of
/// one repository at a time — their locks are TRIED in one transaction
/// (`forge_db::review::try_lock_version_refs`; one another run holds is
/// left for the next run, debug `forge.review.merge_results_prune_busy`),
/// and their merge refs are deleted by one read and one compare-and-swap
/// transaction (`forge_git::Git::delete_merge_result_refs`; a refused
/// transaction falls back to one swap each). A failure on one merge
/// request (or on a whole batch: its lock, its read, its refs) is logged at
/// warn with its code per merge request and the rest go on (the next run
/// tries again); a failure to list is returned.
pub async fn prune_merge_results(
    db: &Db,
    checker: &Mergeability,
    limit: i64,
    request_id: &RequestId,
) -> Result<PruneReport, ForgeError> {
    let candidates = review::merge_results_to_prune(db, limit).await?;
    let mut report = PruneReport {
        visited: candidates.len(),
        ..PruneReport::default()
    };
    let mut by_repo: BTreeMap<RepoId, Vec<&review::PruneCandidate>> = BTreeMap::new();
    for c in &candidates {
        by_repo.entry(c.repository).or_default().push(c);
    }
    for list in by_repo.values() {
        for chunk in list.chunks(PRUNE_CHUNK) {
            checker
                .prune_chunk(db, chunk, request_id, &mut report)
                .await;
        }
    }
    Ok(report)
}

/// One merge request's prune failed (tried again next run).
fn prune_failed(request_id: &RequestId, c: &review::PruneCandidate, e: &ForgeError) {
    tracing::warn!(
        target: "forge_review",
        event = "forge.review.merge_results_prune_failed",
        request_id = %request_id,
        error_code = e.code().id(),
        merge_request_id = c.merge_request.get(),
        iid = c.iid,
        error = %e,
        "could not prune merge results; tried again next run"
    );
}

/// What the prune did for one merge request: (ref deleted, rows removed).
type Pruned<'a> = (&'a review::PruneCandidate, Result<(bool, u64), ForgeError>);

impl Mergeability {
    /// One batch of [`prune_merge_results`] (one repository).
    async fn prune_chunk(
        &self,
        db: &Db,
        chunk: &[&review::PruneCandidate],
        request_id: &RequestId,
        report: &mut PruneReport,
    ) {
        let mrs: Vec<forge_core::MergeRequestId> = chunk.iter().map(|c| c.merge_request).collect();
        let mut locks = match review::try_lock_version_refs(db, &mrs).await {
            Ok(locks) => locks,
            Err(e) => {
                for c in chunk {
                    prune_failed(request_id, c, &e);
                }
                return;
            }
        };
        let busy: Vec<i64> = mrs
            .iter()
            .filter(|m| !locks.held().contains(m))
            .map(|m| m.get())
            .collect();
        if !busy.is_empty() {
            tracing::debug!(
                target: "forge_review",
                event = "forge.review.merge_results_prune_busy",
                request_id = %request_id,
                merge_request_ids = ?busy,
                "merge requests whose refs lock another run holds; pruned next run"
            );
        }
        let held: Vec<&review::PruneCandidate> = chunk
            .iter()
            .copied()
            .filter(|c| locks.held().contains(&c.merge_request))
            .collect();
        let outcome = self.prune_locked(db, &mut locks, &held).await;
        locks.release().await;
        let done = match outcome {
            Ok(done) => done,
            Err(e) => {
                for c in &held {
                    prune_failed(request_id, c, &e);
                }
                return;
            }
        };
        for (c, result) in done {
            match result {
                Ok((deleted, removed)) => {
                    report.refs_deleted += usize::from(deleted);
                    report.rows_removed += removed;
                    if deleted || removed > 0 {
                        tracing::info!(
                            target: "forge_review",
                            event = "forge.review.merge_results_pruned",
                            request_id = %request_id,
                            merge_request_id = c.merge_request.get(),
                            iid = c.iid,
                            ref_deleted = deleted,
                            rows_removed = removed,
                            "merge results of a closed or merged merge request pruned"
                        );
                    }
                }
                Err(e) => prune_failed(request_id, c, &e),
            }
        }
    }

    /// Under `locks`: the not-open ones of `held`, their merge refs
    /// deleted together, then their rows one by one. `Err`: the whole
    /// batch (its read, its lock, its refs).
    async fn prune_locked<'a>(
        &self,
        db: &Db,
        locks: &mut review::RefsLocks,
        held: &[&'a review::PruneCandidate],
    ) -> Result<Vec<Pruned<'a>>, ForgeError> {
        let Some(first) = held.first() else {
            return Ok(Vec::new());
        };
        let repo = first.repository;
        let closed = locks.not_open().await?;
        let todo: Vec<&review::PruneCandidate> = held
            .iter()
            .copied()
            .filter(|c| closed.contains(&c.merge_request))
            .collect();
        if todo.is_empty() {
            return Ok(Vec::new());
        }
        locks.alive().await?;
        let iids: Vec<i64> = todo.iter().map(|c| c.iid).collect();
        // Each merge request's merge ref: deleted or not, or its own failure.
        let mut refs: Vec<Result<bool, ForgeError>> = Vec::with_capacity(todo.len());
        match self
            .git
            .delete_merge_result_refs(&self.storage, repo, &iids, left_locks(locks))
            .await
        {
            Ok(deleted) => refs.extend(todo.iter().map(|c| Ok(deleted.contains(&c.iid)))),
            // git refused the transaction (a ref moved between the read and
            // the delete): one swap each, each merge request its own answer.
            Err(e) if e.code() == ErrorCode::GitProcessFailed => {
                tracing::debug!(
                    target: "forge_review",
                    event = "forge.review.merge_results_prune_one_by_one",
                    error_code = e.code().id(),
                    repo_id = repo.get(),
                    merge_requests = todo.len(),
                    error = %e,
                    "the batched delete was refused; deleting the merge refs one by one"
                );
                for c in &todo {
                    // A lost lock ends the batch (nothing more is written).
                    locks.alive().await?;
                    refs.push(
                        self.git
                            .set_merge_result_ref(
                                &self.storage,
                                repo,
                                c.iid,
                                None,
                                left_locks(locks),
                            )
                            .await
                            .map(|change| matches!(change, MergeRefChange::Deleted { .. })),
                    );
                }
            }
            Err(e) => return Err(e),
        }
        // The rows of the merge requests whose ref is settled, still under
        // the locks, in one statement.
        locks.alive().await?;
        let settled: Vec<forge_core::MergeRequestId> = todo
            .iter()
            .zip(&refs)
            .filter(|(_, r)| r.is_ok())
            .map(|(c, _)| c.merge_request)
            .collect();
        let removed = review::prune_merge_results(db, &settled).await?;
        Ok(todo
            .into_iter()
            .zip(refs)
            .map(|(c, r)| {
                let rows = removed.get(&c.merge_request).copied().unwrap_or(0);
                (c, r.map(|deleted| (deleted, rows)))
            })
            .collect())
    }
}

/// What is left of the hold of `locks`, at most [`WRITE_TIMEOUT`].
fn left_locks(locks: &review::RefsLocks) -> Duration {
    locks
        .deadline()
        .saturating_duration_since(tokio::time::Instant::now())
        .min(WRITE_TIMEOUT)
}

/// The job failed for good (`cause`: its last error): end its request as
/// `check_failed reason=job_failed` and log `FG-REVIEW-0003` once (the
/// worker logs `cause` itself). A request already superseded or decided is
/// left alone. A failure to write is logged here and not returned: the
/// sweep's reaper ends the row later (`job_stale`).
pub async fn fail(
    db: &Db,
    request: MergeabilityRequest,
    request_id: &RequestId,
    cause: &ForgeError,
) {
    let MergeabilityRequest {
        merge_request: mr,
        check_seq: seq,
    } = request;
    match review::fail_check(db, mr, seq).await {
        Ok(true) => {
            let e = review::not_checked("job_failed");
            tracing::warn!(
                target: "forge_review",
                event = "forge.review.mergeability_not_checked",
                error_code = e.code().id(),
                request_id = %request_id,
                reason = "job_failed",
                merge_request_id = mr.get(),
                check_seq = seq,
                cause_code = cause.code().id(),
                "the mergeability job failed for good; stored check_failed"
            );
        }
        Ok(false) => {}
        Err(e) => tracing::warn!(
            target: "forge_review",
            event = "forge.review.mergeability_fail_unrecorded",
            error_code = e.code().id(),
            request_id = %request_id,
            merge_request_id = mr.get(),
            check_seq = seq,
            error = %e,
            "could not store job_failed; the sweep ends the row as job_stale"
        ),
    }
}

#[cfg(test)]
#[path = "mergeability_tests.rs"]
mod tests;
