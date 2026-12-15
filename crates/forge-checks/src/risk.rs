//! `forge/risk` (M3 X7, plan 04 M-6 layer 1, ADR-0023 Amendment X7): the
//! deterministic risk rules ([`forge_core::risk`]) applied to a merge
//! request head. Deterministic: the same commits give the same run, and
//! nothing a commit says (a message, a file) can lower it.
//!
//! [`Risk::run`] evaluates one `check.risk` job (a head): the target
//! branches of the open merge requests that have it as a version
//! ([`forge_db::checks::risk::risk_targets`]), then for each target the
//! diff from the merge base to the head (`diff-tree -M`, renames paired),
//! the path rules, the text of the few files that matter (new migrations,
//! deploy files, and every added or edited text file for secrets, at most
//! [`Limits::max_content_files`] of at most [`Limits::max_file_bytes`]
//! each) and the mass-deletion rule against the target's tree.
//! [`assess`] turns that into the run; `forge_db::checks::record_forge_check_run`
//! writes it (no reporter: forge's own worker).
//!
//! The AI asset rules (`ai_case_raw_data` stop, `ai_asset` warn; plan 17
//! §1.7, ADR-0035) run only for a project whose `ai_assets.enabled` is on,
//! read once per run: any other project's `evals/` or `skills/` is never
//! matched, and its runs are exactly what they were.
//!
//! The merge result (M4 close, [`MergeResultAssessor`]): the merge queue
//! asks for the same rules on the combined tree it will write to a target —
//! the diff from the target tip a train was built on to a step of the train
//! — before an auto-merge entry lands. [`Risk::assess_merge_result`] runs
//! the very same per-target evaluation with that tip as the base, turns it
//! into the run with [`assess`] and reads it with
//! [`forge_core::auto_merge::deterministic_layer`], as the auto-merge reads
//! a head's run. Nothing is recorded (the queue logs what it decides).
//!
//! Conclusions: `success` — nothing found; `neutral` — only `warn` findings,
//! or part of the head could not be assessed (`FG-REVIEW-0024` /
//! `FG-REVIEW-0025`: never a `success`); `failure` — a `stop` rule
//! (`FG-REVIEW-0023`). A run names rule, path and line, never the matched
//! text. [`Risk::fail`] / [`record_error`] record `error` when a job dies
//! for good, so a head is never left without an answer.

use std::sync::Arc;
use std::time::Duration;

use forge_core::auto_merge::{
    deterministic_layer, MergeResultAssessor, MergeResultFuture, MergeResultRange, RiskVerdict,
    TrainRange, TrainResultFuture,
};
use forge_core::checks::CheckRun;
use forge_core::checks::{
    CheckAnnotationLevel, CheckConclusion, CheckStatus, MAX_CHECK_ANNOTATIONS,
    MAX_CHECK_SUMMARY_BYTES, RISK_CHECK,
};
use forge_core::namespace_resolver::ProjectAccessLoader;
use forge_core::risk::{
    ai_asset_path_findings, ai_case_content_kind, content_findings, content_kind, level,
    mass_deletion, path_findings, sort_findings, symlink_findings, ChangeStatus, ChangedFile,
    ContentKind, Finding, RiskLevel, MASS_DELETE_FILES, MASS_DELETE_LINES, MAX_CHANGED_FILES,
};
use forge_core::{CheckName, ObjectId, ProjectId, RefName, RepoId, RepositoryState, RequestId};
use forge_db::change::{Actor, ChangeContext};
use forge_db::checks::risk::{risk_targets, RiskRequest, RiskTargets};
use forge_db::checks::{record_forge_check_run, CheckAnnotation, NewCheckRun, Reported};
use forge_db::Db;
use forge_errors::{ErrorCode, ForgeError};
use forge_git::browse::{Browser, RefLookup, RepoPath, SmallFile};
use forge_git::risk_inputs::RiskDiff;
use forge_git::secret_scan::{self, SecretScan};
use forge_git::{Git, RefSnapshot, StorageRoot};

use crate::agent_lock::{AgentLock, LockVerdict};
use crate::validate::relative_path;

/// One lookup of the project.
pub const LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);
/// One git call (the diff, the merge base, the tree count).
pub const GIT_TIMEOUT: Duration = Duration::from_secs(20);
/// The whole evaluation before the write (the handler ends a slow run
/// itself, well inside the job's 90 s, and answers `error` on its last
/// attempt: 45 + 10 + 10 < 90).
pub const EVALUATION_BUDGET: Duration = Duration::from_secs(45);
/// One write of the run (the evaluation's, or `error`'s).
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// The findings one target keeps (worst first).
pub const MAX_FINDINGS_PER_TARGET: usize = 1000;

/// What bounds the work of one run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// More changed files than this is a `stop` (`too_many_changes`).
    pub max_changed_files: usize,
    /// Files whose text is read at most (the rest is counted).
    pub max_content_files: usize,
    /// A larger file is not read (and counted).
    pub max_file_bytes: u64,
    /// Files counted in the target's tree for the mass-deletion share.
    pub max_tree_entries: usize,
    /// Symbolic links whose target is read (an unread one is an
    /// `agent_config` stop: it cannot be shown not to reach `.claude`).
    pub max_symlinks: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_changed_files: MAX_CHANGED_FILES,
            max_content_files: 60,
            // 3 MiB (was 256 KiB): a long decision log or a locale file
            // over 256 KiB left every change to it `content_not_scanned`,
            // so auto-merge never took it. Files are read one at a time.
            max_file_bytes: 3 * 1024 * 1024,
            max_tree_entries: 200_000,
            max_symlinks: 20,
        }
    }
}

/// The findings for one target branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetFindings {
    /// The branch's short name.
    pub target: String,
    /// Changed files looked at.
    pub files: usize,
    pub findings: Vec<Finding>,
}

/// Everything the rules found for a head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Evaluation {
    pub targets: Vec<TargetFindings>,
    /// Findings about the head as a whole (no target to compare with).
    pub general: Vec<Finding>,
}

/// The rules that say part of the head was not assessed (`warn`,
/// `FG-REVIEW-0025`).
const NOT_ASSESSED: &[&str] = &[
    "no_open_merge_request",
    "target_missing",
    "no_common_history",
    "non_utf8_path",
    "content_not_scanned",
    "targets_not_assessed",
];

/// The longest annotation message (the table's CHECK, 4 KiB).
const MAX_MESSAGE_BYTES: usize = 4096;

fn code_of(finding: &Finding) -> ErrorCode {
    match finding.level {
        RiskLevel::Stop => ErrorCode::RiskStop,
        RiskLevel::Warn | RiskLevel::Ok => {
            if NOT_ASSESSED.contains(&finding.rule) {
                ErrorCode::RiskNotAssessed
            } else {
                ErrorCode::RiskWarn
            }
        }
    }
}

/// The conclusion of a level: `stop` is a `failure` (a required
/// `forge/risk` is not satisfied and M4's auto-merge does not merge it),
/// `warn` a `neutral`.
pub fn conclusion_of(level: RiskLevel) -> CheckConclusion {
    match level {
        RiskLevel::Ok => CheckConclusion::Success,
        RiskLevel::Warn => CheckConclusion::Neutral,
        RiskLevel::Stop => CheckConclusion::Failure,
    }
}

/// `text` cut to at most `max` bytes on a character boundary, ending with
/// `…` when cut (the run is shortened, never refused).
fn clip(mut text: String, max: usize) -> String {
    const MARK: char = '…';
    if text.len() <= max {
        return text;
    }
    let mut end = max.saturating_sub(MARK.len_utf8());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push(MARK);
    text
}

/// A path as shown in the summary: control characters replaced.
fn shown(path: &str) -> String {
    path.chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

fn describe(f: &Finding) -> String {
    let place = match (&f.path, f.line) {
        (Some(p), Some(l)) => format!(" {}:{l}", shown(p)),
        (Some(p), None) => format!(" {}", shown(p)),
        (None, _) => String::new(),
    };
    format!(
        "- {} {}{place} — {} [{}]",
        f.level.as_str(),
        f.rule,
        f.reason,
        code_of(f).id()
    )
}

/// The run for what was found (module docs: the conclusions).
pub fn assess(evaluation: &Evaluation) -> Result<NewCheckRun, ForgeError> {
    let name = CheckName::parse(RISK_CHECK).map_err(|_| {
        ForgeError::new(ErrorCode::Internal).with_context("reason", "risk_name_invalid")
    })?;
    let all: Vec<&Finding> = evaluation
        .targets
        .iter()
        .flat_map(|t| t.findings.iter())
        .chain(evaluation.general.iter())
        .collect();
    let worst = all.iter().map(|f| f.level).max().unwrap_or(RiskLevel::Ok);
    let stops = all.iter().filter(|f| f.level == RiskLevel::Stop).count();
    let warns = all.iter().filter(|f| f.level == RiskLevel::Warn).count();
    let names: Vec<&str> = evaluation
        .targets
        .iter()
        .map(|t| t.target.as_str())
        .collect();
    let head = if worst == RiskLevel::Ok {
        let files: usize = evaluation.targets.iter().map(|t| t.files).sum();
        format!(
            "No risk found against {} ({files} changed file(s) checked). Deterministic rules only (plan 04 M-6, layer 1).",
            names.join(", ")
        )
    } else {
        let mut codes: Vec<&str> = all.iter().map(|f| code_of(f).id()).collect();
        codes.sort_unstable();
        codes.dedup();
        format!(
            "{}: {stops} stop, {warns} warn [{}]. Deterministic rules only (plan 04 M-6, layer 1); rule, path and line are named, never the matched text.",
            worst.as_str().to_ascii_uppercase(),
            codes.join(", ")
        )
    };
    let mut lines = vec![head];
    for t in &evaluation.targets {
        lines.push(format!(
            "target {} ({} changed file(s)):",
            t.target, t.files
        ));
        if t.findings.is_empty() {
            lines.push("- no finding".to_owned());
        }
        lines.extend(t.findings.iter().map(describe));
    }
    lines.extend(evaluation.general.iter().map(describe));

    // The annotations: worst first, paths a run can hold, once each.
    let mut noted: Vec<&Finding> = all.clone();
    noted.sort_by(|a, b| {
        (std::cmp::Reverse(a.level), &a.path, a.line, a.rule).cmp(&(
            std::cmp::Reverse(b.level),
            &b.path,
            b.line,
            b.rule,
        ))
    });
    noted.dedup_by(|a, b| a.rule == b.rule && a.path == b.path && a.line == b.line);
    let annotations: Vec<CheckAnnotation> = noted
        .into_iter()
        .filter_map(|f| {
            let path = f.path.as_deref().filter(|p| relative_path(p))?;
            let line = f.line.unwrap_or(1).max(1);
            Some(CheckAnnotation {
                path: path.to_owned(),
                start_line: line,
                end_line: line,
                level: match f.level {
                    RiskLevel::Stop => CheckAnnotationLevel::Failure,
                    RiskLevel::Warn => CheckAnnotationLevel::Warning,
                    RiskLevel::Ok => CheckAnnotationLevel::Notice,
                },
                message: clip(
                    format!("{}: {} [{}]", f.rule, f.reason, code_of(f).id()),
                    MAX_MESSAGE_BYTES,
                ),
                title: None,
            })
        })
        .take(MAX_CHECK_ANNOTATIONS)
        .collect();
    Ok(NewCheckRun {
        name,
        status: CheckStatus::Completed,
        conclusion: Some(conclusion_of(worst)),
        summary: clip(lines.join("\n"), MAX_CHECK_SUMMARY_BYTES),
        details_url: None,
        annotations,
    })
}

/// The `check.risk` job's work (module docs).
#[derive(Clone)]
pub struct Risk {
    db: Db,
    git: Git,
    storage: StorageRoot,
    browse: Browser,
    agent_lock: AgentLock,
    projects: Arc<dyn ProjectAccessLoader>,
    budget: Duration,
    limits: Limits,
}

impl std::fmt::Debug for Risk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Risk").finish_non_exhaustive()
    }
}

/// What one run did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ran {
    Recorded(Box<Reported>),
    /// The project is gone (purged): nothing to record.
    ProjectGone,
}

fn context(request_id: &RequestId) -> ChangeContext {
    ChangeContext::new(Actor::System, request_id.clone()) // clone: the change owns its id
}

/// Write the run within [`WRITE_TIMEOUT`] (`FG-WEB-0002
/// operation=risk_record` past it: nothing is committed).
async fn record(
    db: &Db,
    request: &RiskRequest,
    request_id: &RequestId,
    new: &NewCheckRun,
) -> Result<Reported, ForgeError> {
    let ctx = context(request_id);
    let write = record_forge_check_run(db, &ctx, (request.project, &request.head), new);
    match tokio::time::timeout(WRITE_TIMEOUT, write).await {
        Ok(written) => written,
        Err(_) => Err(ForgeError::new(ErrorCode::RequestTimeout)
            .with_context("operation", "risk_record")
            .with_context("timeout_ms", WRITE_TIMEOUT.as_millis())),
    }
}

fn internal(reason: &'static str) -> ForgeError {
    ForgeError::new(ErrorCode::Internal).with_context("reason", reason)
}

fn rule(id: &'static str) -> Result<Finding, ForgeError> {
    Finding::for_rule(id).ok_or_else(|| internal("unknown_risk_rule"))
}

impl Risk {
    /// `projects` is forge-db's (`Db` implements it); tests inject others.
    pub fn new(
        db: Db,
        git: Git,
        storage: StorageRoot,
        browse: Browser,
        projects: Arc<dyn ProjectAccessLoader>,
    ) -> Self {
        Self {
            agent_lock: AgentLock::new(db.clone(), browse.clone()), // clone: pool and cache handles
            db,
            git,
            storage,
            browse,
            projects,
            budget: EVALUATION_BUDGET,
            limits: Limits::default(),
        }
    }

    /// The same, with another evaluation budget (tests).
    #[must_use]
    pub fn with_budget(mut self, budget: Duration) -> Self {
        self.budget = budget;
        self
    }

    /// The same, with other limits (tests).
    #[must_use]
    pub fn with_limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    /// Evaluate `request`'s head against the targets of its open merge
    /// requests and record the run. Errors (nothing written): the
    /// project's lookup, the targets' query (`FG-DB-*`), the repository
    /// not ready (`FG-REPO-0016`), git (`FG-GIT-*`), the write, the
    /// evaluation's deadline (`FG-WEB-0002 operation=risk`).
    pub async fn run(
        &self,
        request: &RiskRequest,
        request_id: &RequestId,
    ) -> Result<Ran, ForgeError> {
        self.run_known(request, request_id, None).await
    }

    /// [`Self::run`] whose target tips are answered by `known` where it
    /// covers a target branch (the prepare job's one ref read, ADR-0037
    /// Amendment 2026-11-29 d); any other target is read from git.
    pub async fn run_known(
        &self,
        request: &RiskRequest,
        request_id: &RequestId,
        known: Option<&RefSnapshot>,
    ) -> Result<Ran, ForgeError> {
        let targets = risk_targets(&self.db, request.project, &request.head).await?;
        self.run_against_known(request, &targets, request_id, known)
            .await
    }

    /// The same for the given `targets` (what [`Self::run`] reads).
    pub async fn run_against(
        &self,
        request: &RiskRequest,
        targets: &RiskTargets,
        request_id: &RequestId,
    ) -> Result<Ran, ForgeError> {
        self.run_against_known(request, targets, request_id, None)
            .await
    }

    async fn run_against_known(
        &self,
        request: &RiskRequest,
        targets: &RiskTargets,
        request_id: &RequestId,
        known: Option<&RefSnapshot>,
    ) -> Result<Ran, ForgeError> {
        let evaluated =
            tokio::time::timeout(self.budget, self.evaluate(request, targets, known)).await;
        let evaluation = match evaluated {
            Ok(evaluation) => evaluation?,
            // Dropping the evaluation stops its git work (killed and
            // reaped by forge-git) and its reads.
            Err(_) => {
                return Err(ForgeError::new(ErrorCode::RequestTimeout)
                    .with_context("operation", "risk")
                    .with_context("timeout_ms", self.budget.as_millis()))
            }
        };
        let Some((evaluation, repo, lock)) = evaluation else {
            tracing::info!(
                target: "forge_checks",
                event = "forge.risk.project_gone",
                request_id = %request_id,
                project_id = request.project.get(),
                head_sha = request.head.as_str(),
                "the project is gone; no risk run recorded"
            );
            return Ok(Ran::ProjectGone);
        };
        let new = assess(&evaluation)?;
        let reported = record(&self.db, request, request_id, &new).await?;
        // Plan 16 A7: `forge/agent-lock` on the same head, from the same
        // verification the `agent_config` rule read.
        let lock_run = crate::agent_lock::run_of(&lock)?;
        let lock_reported = record(&self.db, request, request_id, &lock_run).await?;
        let first = match &lock {
            LockVerdict::Failed(p) => p.first().map(|p| (p.code.id(), p.reason)),
            LockVerdict::NoConfig | LockVerdict::Verified { .. } => None,
        };
        tracing::info!(
            target: "forge_checks",
            event = "forge.agent_lock.recorded",
            request_id = %request_id,
            project_id = request.project.get(),
            repo_id = repo.get(),
            head_sha = request.head.as_str(),
            conclusion = lock_run.conclusion.map(CheckConclusion::as_str),
            first_error_code = first.map(|f| f.0),
            first_reason = first.map(|f| f.1),
            check_run_id = lock_reported.run.id,
            "agent lock verified"
        );
        let all: Vec<&Finding> = evaluation
            .targets
            .iter()
            .flat_map(|t| t.findings.iter())
            .chain(evaluation.general.iter())
            .collect();
        tracing::info!(
            target: "forge_checks",
            event = "forge.risk.recorded",
            request_id = %request_id,
            project_id = request.project.get(),
            head_sha = request.head.as_str(),
            level = level_of(&all).as_str(),
            findings = all.len(),
            targets = evaluation.targets.len(),
            conclusion = new.conclusion.map(CheckConclusion::as_str),
            check_run_id = reported.run.id,
            "risk evaluated"
        );
        Ok(Ran::Recorded(Box::new(reported)))
    }

    /// Everything before the write (`None`: the project is gone): the
    /// evaluation, the repository and the head's agent lock (plan 16 A7).
    async fn evaluate(
        &self,
        request: &RiskRequest,
        targets: &RiskTargets,
        known: Option<&RefSnapshot>,
    ) -> Result<Option<(Evaluation, RepoId, LockVerdict)>, ForgeError> {
        let project = request.project;
        let loaded =
            match tokio::time::timeout(LOOKUP_TIMEOUT, self.projects.load_project(project, None))
                .await
            {
                Ok(loaded) => loaded?,
                Err(_) => {
                    return Err(ForgeError::new(ErrorCode::RequestTimeout)
                        .with_context("operation", "project_load")
                        .with_context("timeout_ms", LOOKUP_TIMEOUT.as_millis()))
                }
            };
        let Some(record) = loaded else {
            return Ok(None);
        };
        let repo = record.repository;
        if repo.state != RepositoryState::Ready {
            return Err(ForgeError::new(ErrorCode::RepositoryNotReady)
                .with_context("repo_id", repo.id.get())
                .with_context("project_id", project.get())
                .with_context("state", repo.state.as_str()));
        }
        // Plan 17 §0.4: the AI asset rules only for an opted-in project.
        let ai_assets = match tokio::time::timeout(
            LOOKUP_TIMEOUT,
            forge_db::ai_assets::setting(&self.db, project),
        )
        .await
        {
            Ok(setting) => setting?.enabled,
            Err(_) => {
                return Err(ForgeError::new(ErrorCode::RequestTimeout)
                    .with_context("operation", "ai_assets_setting")
                    .with_context("timeout_ms", LOOKUP_TIMEOUT.as_millis()))
            }
        };
        let mut evaluation = Evaluation {
            targets: Vec::with_capacity(targets.targets.len()),
            general: Vec::new(),
        };
        if targets.targets.is_empty() {
            evaluation.general.push(rule("no_open_merge_request")?);
        }
        if targets.more {
            evaluation.general.push(rule("targets_not_assessed")?);
        }
        let lock = self.agent_lock.verify(repo.id, &request.head).await?;
        for target in &targets.targets {
            evaluation.targets.push(
                self.target(repo.id, target, &request.head, (ai_assets, known), &lock)
                    .await?,
            );
        }
        Ok(Some((evaluation, repo.id, lock)))
    }

    /// One target branch: the head's diff from the merge base (`ai_assets`:
    /// the project's `ai_assets.enabled`, module docs).
    async fn target(
        &self,
        repo: RepoId,
        target: &RefName,
        head: &ObjectId,
        (ai_assets, known): (bool, Option<&RefSnapshot>),
        lock: &LockVerdict,
    ) -> Result<TargetFindings, ForgeError> {
        let found = match known.and_then(|k| k.branch_lookup(target)) {
            Some(tip) => tip,
            None => {
                // The cached ref list may be older than the target's tip. A
                // reader's refresh, not a ref write: nothing is announced.
                self.browse.forget_refs(repo);
                self.browse.find_ref(repo, target).await?
            }
        };
        let tip = match found {
            RefLookup::Commit(rev) => ObjectId::parse(&rev.commit)
                .map_err(|_| internal("invalid_commit_id").with_context("repo_id", repo.get()))?,
            RefLookup::Missing | RefLookup::NotACommit => {
                let mut found = TargetFindings {
                    target: short_name(target),
                    files: 0,
                    findings: Vec::new(),
                };
                found.findings.push(rule("target_missing")?);
                return Ok(found);
            }
        };
        self.target_at(repo, target, &tip, head, ai_assets, None, Some(lock))
            .await
    }

    /// One target branch at `tip`: the diff from the merge base of `tip`
    /// and `head` to `head`, every rule (the head's run, and the merge
    /// result's, where `tip` is the train's base and `head` a step of it —
    /// the merge base is then `tip` itself).
    #[allow(clippy::too_many_arguments)] // the per-target evaluation's inputs
    async fn target_at(
        &self,
        repo: RepoId,
        target: &RefName,
        tip: &ObjectId,
        head: &ObjectId,
        ai_assets: bool,
        // Plan 18 S7: the merge base already known (a train's steps all
        // descend from its base: found once for the whole train).
        known_base: Option<&ObjectId>,
        // Plan 16 A7: the head's agent lock when already verified (a
        // merge result's is verified here, only when needed).
        lock: Option<&LockVerdict>,
    ) -> Result<TargetFindings, ForgeError> {
        let mut found = TargetFindings {
            target: short_name(target),
            files: 0,
            findings: Vec::new(),
        };
        let base = match known_base {
            Some(base) => Some(base.clone()), // clone: owned like git's answer
            None => {
                self.git
                    .merge_base(&self.storage, repo, tip, head, GIT_TIMEOUT)
                    .await?
            }
        };
        let Some(base) = base else {
            found.findings.push(rule("no_common_history")?);
            return Ok(found);
        };
        let (files, non_utf8) = match self
            .git
            .risk_diff(
                &self.storage,
                repo,
                &base,
                head,
                self.limits.max_changed_files,
                GIT_TIMEOUT,
            )
            .await?
        {
            RiskDiff::Complete(files) => (files, false),
            RiskDiff::TooMany => {
                found.findings.push(rule("too_many_changes")?);
                return Ok(found);
            }
            // Not assessed as a whole (never a `success`), but every path
            // rule still runs on the lossily decoded paths: a non-UTF-8 name
            // must not hide a `.claude/` hook beside it.
            RiskDiff::NonUtf8(files) => (files, true),
        };
        if non_utf8 {
            found.findings.push(rule("non_utf8_path")?);
        }
        found.files = files.len();
        for file in &files {
            found.findings.extend(path_findings(file));
            if ai_assets {
                found.findings.extend(ai_asset_path_findings(file));
            }
        }
        found
            .findings
            .extend(self.symlinks(repo, head, &files).await?);
        if let Some(f) = self.mass_deletion(repo, &base, &files).await? {
            found.findings.push(f);
        }
        found
            .findings
            .extend(self.contents(repo, head, &files, ai_assets).await?);
        self.locked_agent_config(repo, head, lock, &mut found.findings)
            .await?;
        sort_findings(&mut found.findings);
        found.findings.dedup();
        found.findings.truncate(MAX_FINDINGS_PER_TARGET);
        Ok(found)
    }

    /// Plan 16 A7 (ADR-0017 Amendment A7): an `agent_config` finding on a
    /// managed path (`.claude/**`, `CLAUDE.md`, `.mcp.json`) or the lock
    /// itself becomes `agent_config_locked` (warn) when `forge/agent-lock`
    /// verifies the commit: the change is exactly signed, published,
    /// unrevoked parts. Anything else (`.gitstation/**` beside the lock, a
    /// nested `CLAUDE.md`, a symlink into `.claude`, a name folded to
    /// `.claude`) stays a stop; so does every finding when the lock fails.
    async fn locked_agent_config(
        &self,
        repo: RepoId,
        head: &ObjectId,
        lock: Option<&LockVerdict>,
        findings: &mut [Finding],
    ) -> Result<(), ForgeError> {
        let lockable = |f: &Finding| {
            f.rule == "agent_config"
                && f.path
                    .as_deref()
                    .is_some_and(|p| forge_agent::is_managed_path(p) || p == forge_agent::LOCK_PATH)
        };
        if !findings.iter().any(lockable) {
            return Ok(());
        }
        // Security review A7: only signed, published, official parts lift
        // the stop; a lock with hand-added `custom` files (whose approval
        // forge does not check yet) or a community (unreviewed) part (plan
        // 16 §11.1 P0) keeps it — the `forge/agent-lock` summary says why.
        let verified = match lock {
            Some(v) => v.lifts_agent_config_stop(),
            None => self
                .agent_lock
                .verify(repo, head)
                .await?
                .lifts_agent_config_stop(),
        };
        if !verified {
            return Ok(());
        }
        let locked = rule("agent_config_locked")?;
        for f in findings.iter_mut().filter(|f| lockable(f)) {
            let path = f.path.take();
            *f = Finding {
                path,
                ..locked.clone() // clone: one finding per path
            };
        }
        Ok(())
    }

    /// The mass-deletion rule; the target's tree is counted only when the
    /// absolute thresholds are reached.
    async fn mass_deletion(
        &self,
        repo: RepoId,
        base: &ObjectId,
        files: &[ChangedFile],
    ) -> Result<Option<Finding>, ForgeError> {
        let lines: u64 = files
            .iter()
            .map(|f| f.deleted.unwrap_or(0))
            .fold(0, u64::saturating_add);
        let removed = files
            .iter()
            .filter(|f| f.status == ChangeStatus::Deleted)
            .count();
        if lines < MASS_DELETE_LINES
            && u64::try_from(removed).unwrap_or(u64::MAX) < MASS_DELETE_FILES
        {
            return Ok(None);
        }
        let totals = self
            .git
            .tree_totals(
                &self.storage,
                repo,
                base,
                self.limits.max_tree_entries,
                GIT_TIMEOUT,
            )
            .await?;
        Ok(mass_deletion(files, &totals))
    }

    /// The `agent_config` findings of the symbolic links added or changed:
    /// each link's target (its blob) resolved against its directory. A link
    /// whose target cannot be read — past [`Limits::max_symlinks`], a path
    /// that was not UTF-8, no longer resolvable, or longer than a blob read
    /// — fails closed: it cannot be shown not to reach `.claude`.
    async fn symlinks(
        &self,
        repo: RepoId,
        head: &ObjectId,
        files: &[ChangedFile],
    ) -> Result<Vec<Finding>, ForgeError> {
        let links = files
            .iter()
            .filter(|f| f.new_mode == 0o120_000 && f.status != ChangeStatus::Deleted);
        let mut found = Vec::new();
        for (index, link) in links.enumerate() {
            let unread = |reason: &'static str| -> Result<Finding, ForgeError> {
                tracing::info!(
                    target: "forge_checks",
                    event = "forge.risk.symlink_unread",
                    repo_id = repo.get(),
                    head_sha = head.as_str(),
                    reason,
                    "a symbolic link's target was not read; it is held as agent configuration"
                );
                Ok(rule("agent_config")?.at(&link.path))
            };
            if index >= self.limits.max_symlinks {
                found.push(unread("over_limit")?);
                continue;
            }
            let Ok(path) = RepoPath::parse(&link.path) else {
                found.push(unread("path_not_parsed")?);
                continue;
            };
            if link.path.contains('\u{fffd}') {
                found.push(unread("non_utf8_path")?);
                continue;
            }
            match self.browse.blob(repo, head.as_str(), &path).await {
                Ok(blob) if !blob.truncated => {
                    found.extend(symlink_findings(&link.path, &blob.content));
                }
                Ok(_) => found.push(unread("target_too_long")?),
                Err(e) if e.code() == ErrorCode::RepositoryPathNotResolved => {
                    found.push(unread("not_resolved")?);
                }
                Err(e) => return Err(e),
            }
        }
        Ok(found)
    }

    /// The findings in the text of the files that matter, and the note when
    /// some were not read.
    async fn contents(
        &self,
        repo: RepoId,
        head: &ObjectId,
        files: &[ChangedFile],
        ai_assets: bool,
    ) -> Result<Vec<Finding>, ForgeError> {
        // Migrations and deploy files first, then every other file that
        // gained lines. A binary file (git prints `-`: one NUL byte is
        // enough) is a candidate too: the scans run on bytes.
        let mut candidates: Vec<(&ChangedFile, Option<ContentKind>)> = files
            .iter()
            .filter(|f| {
                matches!(f.new_mode, 0o100_644 | 0o100_755)
                    && f.status != ChangeStatus::Deleted
                    && f.added != Some(0)
            })
            .map(|f| {
                let kind = content_kind(f).or_else(|| {
                    if ai_assets {
                        ai_case_content_kind(f)
                    } else {
                        None
                    }
                });
                (f, kind)
            })
            .collect();
        candidates.sort_by_key(|(_, kind)| match kind {
            Some(ContentKind::Sql) => 0,
            Some(ContentKind::Deploy) => 1,
            Some(ContentKind::AiCase) => 2,
            None => 3,
        });
        let mut found = Vec::new();
        let mut unread = 0usize;
        let mut unread_critical = 0usize;
        for (index, (file, kind)) in candidates.into_iter().enumerate() {
            // A file that cannot be shown safe: a new migration or a CI /
            // deploy file is a `stop`, an AI evaluation case one too (it
            // cannot be shown free of raw data), any other is only counted.
            let mut unread_file = |found: &mut Vec<Finding>| -> Result<(), ForgeError> {
                match kind {
                    Some(ContentKind::AiCase) => {
                        unread_critical += 1;
                        found.push(rule("ai_case_raw_data")?.at(&file.path));
                    }
                    Some(ContentKind::Sql | ContentKind::Deploy) => {
                        unread_critical += 1;
                        found.push(rule("critical_content_unread")?.at(&file.path));
                    }
                    None => unread += 1,
                }
                Ok(())
            };
            if index >= self.limits.max_content_files {
                unread_file(&mut found)?;
                continue;
            }
            let Ok(path) = RepoPath::parse(&file.path) else {
                unread_file(&mut found)?;
                continue;
            };
            let bytes = match self
                .browse
                .small_file(repo, head.as_str(), &path, self.limits.max_file_bytes)
                .await?
            {
                SmallFile::Found(bytes) => bytes,
                SmallFile::TooLarge | SmallFile::Absent | SmallFile::NotAFile => {
                    unread_file(&mut found)?;
                    continue;
                }
            };
            if let SecretScan::Found(_) = secret_scan::scan_bytes(&bytes) {
                found.push(rule("secret_in_content")?.at(&file.path));
            }
            if let Some(kind) = kind {
                let text = String::from_utf8_lossy(&bytes);
                found.extend(content_findings(kind, &file.path, &text));
            }
        }
        if unread > 0 || unread_critical > 0 {
            tracing::info!(
                target: "forge_checks",
                event = "forge.risk.content_not_scanned",
                repo_id = repo.get(),
                head_sha = head.as_str(),
                unread,
                unread_critical,
                "some changed files were not read for the risk rules"
            );
        }
        if unread > 0 {
            found.push(rule("content_not_scanned")?);
        }
        Ok(found)
    }

    /// `forge/risk`'s rules on a merge result (module docs): the combined
    /// tree `range.result` against `range.base` on `range.target`, within
    /// the evaluation budget (`FG-WEB-0002 operation=risk_merge_result`
    /// past it). Errors as [`Self::run`]'s evaluation (the repository is
    /// the caller's: its state is not looked up again). Nothing is written.
    pub async fn assess_merge_result(
        &self,
        range: MergeResultRange<'_>,
    ) -> Result<RiskVerdict, ForgeError> {
        let ai_assets = self.ai_assets_enabled(range.project).await?;
        self.judge_merge_result(range, ai_assets, None).await
    }

    /// Every step of a train (plan 18 S7, ADR-0037 (b) 7): the verdicts of
    /// [`Self::assess_merge_result`] on each step, in order, with the
    /// project's AI asset setting read once and the merge base found once
    /// — the train's base, when it is an ancestor of the last step (the
    /// queue builds every step on the one before it, so then it is the
    /// merge base of every step); otherwise each step finds its own. Each
    /// step keeps its own evaluation budget; the caller bounds the whole.
    pub async fn assess_train(
        &self,
        train: TrainRange<'_>,
    ) -> Result<Vec<RiskVerdict>, ForgeError> {
        let Some(last) = train.steps.last() else {
            return Ok(Vec::new());
        };
        let ai_assets = self.ai_assets_enabled(train.project).await?;
        let found = self
            .git
            .merge_base(&self.storage, train.repo, train.base, last, GIT_TIMEOUT)
            .await?;
        let shared = (found.as_ref() == Some(train.base)).then_some(train.base);
        let mut verdicts = Vec::with_capacity(train.steps.len());
        for result in train.steps {
            verdicts.push(
                self.judge_merge_result(train.step(result), ai_assets, shared)
                    .await?,
            );
        }
        Ok(verdicts)
    }

    /// The project's `ai_assets.enabled`, within [`LOOKUP_TIMEOUT`].
    async fn ai_assets_enabled(&self, project: ProjectId) -> Result<bool, ForgeError> {
        match tokio::time::timeout(
            LOOKUP_TIMEOUT,
            forge_db::ai_assets::setting(&self.db, project),
        )
        .await
        {
            Ok(setting) => Ok(setting?.enabled),
            Err(_) => Err(ForgeError::new(ErrorCode::RequestTimeout)
                .with_context("operation", "ai_assets_setting")
                .with_context("timeout_ms", LOOKUP_TIMEOUT.as_millis())),
        }
    }

    /// One merge result judged (module docs), within the evaluation budget.
    async fn judge_merge_result(
        &self,
        range: MergeResultRange<'_>,
        ai_assets: bool,
        known_base: Option<&ObjectId>,
    ) -> Result<RiskVerdict, ForgeError> {
        let evaluated = tokio::time::timeout(
            self.budget,
            self.target_at(
                range.repo,
                range.target,
                range.base,
                range.result,
                ai_assets,
                known_base,
                None,
            ),
        )
        .await;
        let found = match evaluated {
            Ok(found) => found?,
            Err(_) => {
                return Err(ForgeError::new(ErrorCode::RequestTimeout)
                    .with_context("operation", "risk_merge_result")
                    .with_context("timeout_ms", self.budget.as_millis()))
            }
        };
        let evaluation = Evaluation {
            targets: vec![found],
            general: Vec::new(),
        };
        let new = assess(&evaluation)?;
        let run = CheckRun::new(new.status, new.conclusion);
        let verdict = deterministic_layer(run, Some(&new.summary));
        let all: Vec<&Finding> = evaluation
            .targets
            .iter()
            .flat_map(|t| t.findings.iter())
            .collect();
        let stops: Vec<&str> = all
            .iter()
            .filter(|f| f.level == RiskLevel::Stop)
            .map(|f| f.rule)
            .collect();
        tracing::info!(
            target: "forge_checks",
            event = "forge.risk.merge_result_assessed",
            project_id = range.project.get(),
            repo_id = range.repo.get(),
            base_sha = range.base.as_str(),
            result_sha = range.result.as_str(),
            level = level_of(&all).as_str(),
            findings = all.len(),
            stop_rules = %stops.join(","),
            conclusion = new.conclusion.map(CheckConclusion::as_str),
            "risk evaluated on a merge result"
        );
        Ok(verdict)
    }

    /// The job failed for good (its last attempt, or a failure that can
    /// never succeed): record `error` on the head so the check is never
    /// left without an answer. A failure to record it is logged here (the
    /// job's own failure is logged by the job runner).
    pub async fn fail(&self, request: &RiskRequest, request_id: &RequestId, error: &ForgeError) {
        record_error(&self.db, request, request_id, error.code().id()).await;
    }
}

impl MergeResultAssessor for Risk {
    fn assess<'a>(&'a self, range: MergeResultRange<'a>) -> MergeResultFuture<'a> {
        Box::pin(self.assess_merge_result(range))
    }

    fn assess_train<'a>(&'a self, train: TrainRange<'a>) -> TrainResultFuture<'a> {
        Box::pin(Risk::assess_train(self, train))
    }
}

/// A target ref's short name (`refs/heads/` dropped).
fn short_name(target: &RefName) -> String {
    target
        .as_str()
        .strip_prefix("refs/heads/")
        .unwrap_or_else(|| target.as_str())
        .to_owned()
}

fn level_of(findings: &[&Finding]) -> RiskLevel {
    let owned: Vec<Finding> = findings.iter().map(|f| (*f).clone()).collect(); // clone: `level` takes a slice of owned findings
    level(&owned)
}

/// Record `error` on `request`'s head (the job's last failure: `code`) so
/// the check is never left without an answer: [`Risk::fail`], and the
/// worker's sweep for a job that died without one (reaped). Bounded by
/// [`WRITE_TIMEOUT`]. A failure to record it is logged here (`error`).
/// Whether it was recorded.
pub async fn record_error(
    db: &Db,
    request: &RiskRequest,
    request_id: &RequestId,
    code: &str,
) -> bool {
    let recorded = match CheckName::parse(RISK_CHECK) {
        Ok(name) => {
            let new = NewCheckRun {
                name,
                status: CheckStatus::Completed,
                conclusion: Some(CheckConclusion::Error),
                summary: format!(
                    "forge/risk could not be evaluated [{code}] (request {request_id}). \
                     An operator can find the cause in the worker's log by this request id."
                ),
                details_url: None,
                annotations: Vec::new(),
            };
            record(db, request, request_id, &new).await.map(drop)
        }
        Err(_) => Err(internal("risk_name_invalid")),
    };
    match recorded {
        Ok(()) => true,
        Err(e) => {
            tracing::error!(
                target: "forge_checks",
                event = "forge.risk.error_unrecorded",
                error_code = e.code().id(),
                error = %e,
                job_error_code = code,
                request_id = %request_id,
                project_id = request.project.get(),
                head_sha = request.head.as_str(),
                "the failed risk evaluation could not be recorded as error"
            );
            false
        }
    }
}

#[cfg(test)]
#[path = "risk_tests.rs"]
mod tests;
