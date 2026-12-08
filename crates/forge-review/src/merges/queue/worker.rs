//! The merge queue's worker (ADR-0030 §3–§8, §13, §14): [`MergeQueue::tick`]
//! claims one queue that is due, does one step and releases it.
//!
//! A step, from the queue's live batch (at most one):
//!
//! - **none** (and not paused): build a batch — the queued entries in
//!   order, at most the queue's bound (plan 18 S7: `doc_batch_max`, 32,
//!   when neither the base nor the train has a `.forge-ci.yml`;
//!   `ci_batch_max`, 4, otherwise; never past the queue's `batch_limit`,
//!   lowered by a bisection or a cut); an entry that must run alone
//!   (a migration, a `forge/risk` stop, a fast-forward) ends the batch
//!   before it, or is the batch when it is first. Each entry is merged on
//!   the previous step of the train exactly like a merge (merge commit or
//!   squash, the frozen message, the requester and author identities); a
//!   conflicting entry is removed. The train's tip is pointed at by
//!   `refs/merge-queue/<queue_id>/train` and its pipeline (`source =
//!   merge_queue`) is enqueued with the batch — unless the train has no
//!   `.forge-ci.yml`: then no job, and the verdict is "no pipeline" at once
//!   (the job would write nothing; ADR-0030 §5). Such a batch's verdict
//!   is in process (plan 18 S7, ADR-0037 (b) 6): the same tick goes on to
//!   the testing step below — the document lint, the merge result's
//!   judgement and the landing — so a document batch lands in the tick
//!   that built it (its states are still `testing → landing → landed`).
//! - **testing**: an entry that left (dequeued, a new head, closed) or a
//!   target that moved throws the batch away (the entries go back in
//!   order); a pipeline still running waits, past the deadline the batch is
//!   reaped (`FG-CI-0024`); red bisects (`batch_limit` halves; a red batch
//!   of one removes its entry, `FG-CI-0023`); green lands unless paused.
//! - **landing** (a worker stopped mid-landing): settled by asking git.
//!
//! Plan 18 S9 (ADR-0037 (d) 4) — speculative trains: with
//! `merge_queue.speculation_depth` D > 1, a step whose front batch (at
//! depth one) waits for its train's pipeline builds one more batch behind the
//! deepest live one, on that batch's train (`parent_batch_id`, one deeper)
//! — up to D live batches, tested at once. Only the front is decided: it
//! lands only when the target is its base, and the next one becomes the
//! front, its base now the target. A batch that ends without landing (red,
//! abandoned, reaped, a landing that did not happen) ends every batch
//! behind it (`reason=predecessor_failed`, their entries back in order); a
//! bisection applies to the first red batch only. A speculative build
//! never removes an entry for its train step (a conflict or a fast-forward
//! that is not possible on a train that may still fail): the batch stops
//! before it, and the entry is tried again on the target. The one train
//! ref points at the deepest live train (the others are its ancestors).
//! D = 1 (the default) never builds behind a live batch: ADR-0030's queue.
//!
//! Plan 18 S9 overlap (ADR-0037 Amendment 2026-11-29 b): a document front
//! never waits (its verdict is in process), so at D > 1 the step that
//! polls — and lands — it builds the next train on its train at the same
//! time (`MergeQueue::poll_front`); a build that commits after the front
//! landed is the new front, one whose front ended otherwise is refused.
//!
//! M4 close: before a green batch that holds an auto-merge entry lands,
//! `forge/risk`'s rules judge the merge result — the diff from the batch's
//! base to each step of the train (the combined tree the target will
//! hold), through forge-core's [`MergeResultAssessor`] (forge-checks'
//! rules, never a copy). An auto-merge entry whose step turns a clear
//! result into a stop leaves the queue stopped (`FG-REVIEW-0026
//! reason=merge_result_<class>`); a stop a person's entry brought in before
//! it cuts the batch before the auto-merge entry
//! ([`forge_core::auto_merge::merge_result_decision`]).
//!
//! The landing holds the repository's merge lock (the normal merges' too)
//! from the first decision to the record; every git call is bounded.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use forge_auth::Action;
use forge_core::auto_merge::{
    merge_result_decision, merge_result_reason, MergeResultAssessor, MergeResultDecision,
    ResultStep, TrainRange, MERGE_RESULT_UNAVAILABLE,
};

/// The CI definition at a commit's root (forge-pipelines' `CI_FILE`; the
/// pipeline job reads the same path).
const CI_DEFINITION: &str = ".forge-ci.yml";

/// The whole judgement of one batch's merge result in one step (every
/// train step together, not steps × the assessor's own budget).
pub const MERGE_RESULT_BUDGET: Duration = Duration::from_secs(90);

/// Consecutive failed judgements of one batch's merge result before its
/// auto-merge entries leave the queue (`FG-REVIEW-0026
/// reason=merge_result_unavailable`) and the people's entries go on.
pub const MERGE_RESULT_MAX_FAILURES: u32 = 3;

/// Tests only: run right after a landing's fence, before the auto-merge
/// settings are read again (the toggle race's test).
pub type AfterFence = Arc<dyn Fn() -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;
use forge_core::merge_queue::{
    batch_bound, bisected_limit, builds_behind, BatchState, EntryState, Isolation,
    DEFAULT_CI_BATCH, DEFAULT_DOC_BATCH, DEFAULT_SPECULATION, MAX_REAPS,
};
use forge_core::train_lint::TrainDocLint;
use forge_core::{
    telemetry, CheckConclusion, CheckName, CheckRun, MergeMethod, MergeRequestState, MergeState,
    ObjectId, RefName, RepoId, RequestId,
};
use forge_db::change::{Actor, ChangeContext};
use forge_db::pipelines::{create_job, PipelineRequest, PipelineStatus, Source};
use forge_db::review::merge_queue::{
    self as db, BatchEnd, BatchMember, Claimed, EndedChain, NewBatch, StoredBatch, StoredEntry,
    TrainPipeline, PREDECESSOR_FAILED,
};
use forge_db::review::merges::{self, MergeLock, QueueStep, StoredMerge};
use forge_errors::{ErrorCode, ForgeError};
use forge_git::batched::{CommitGraph, PathPair};
use forge_git::commit::NewCommit;
use forge_git::mergeability::{MergeTree, MergeTreeLimits};
use forge_git::review_inputs::ChangedPaths;
use forge_git::RefChange;

use super::super::execute::{is_refusal, Subject};
use super::super::{account_commit_identity, Merger};
use super::{decide_queued, train_run, Asked, TrainRuns};
use crate::approvals::GitReads;

// Plan 18 S1 (ADR-0037 (b)): the document lint of a train before it lands.
mod train_lint;
// Plan 18 S3 (ADR-0037 (a)): a turn task and its wait for a wake.
mod turn;
pub use turn::{QueueTurn, Roused};

/// The next step of a queue whose step could not run now for a reason no
/// sender announces the end of (a failed step, a landing another worker
/// still holds the merge lock of): at most this, whatever the waiting
/// period is.
const RETRY: Duration = Duration::from_secs(10);

/// Plan 18 S10: the most built batches whose approval git reads a worker
/// keeps for their landing (a queue has at most `speculation_depth` live
/// batches; more than this many queues landing at once read again).
const READ_AHEAD_BATCHES: usize = 64;

/// Plan 18 S10 leftover: the most commits of one walk of a train above its
/// base (its members' commits and its own; a document batch of 32 has
/// about 64). A longer walk is not kept: each record and range is asked of
/// git alone, as before.
const TRAIN_WALK_CAP: usize = 4096;

/// ADR-0037 Amendment 2026-11-29 f: how long past its window a queue's
/// last document build is remembered (its landing, even a slow one, still
/// restarts the window).
const WINDOW_KEPT: Duration = Duration::from_secs(300);

/// What a batch's build read for its landing (plan 18 S10).
#[derive(Debug, Default)]
struct ReadAhead {
    /// Entry → its approval git reads at its head into the batch's base.
    approvals: HashMap<i64, GitReads>,
    /// The train walked above its base once (S10 leftover): each record's
    /// commit list and each merge commit's range, answered by sha.
    walked: Option<Arc<CommitGraph>>,
}

/// The bounds of the queue's worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueLimits {
    /// How long a claimed queue is the worker's (an expired lease is
    /// claimable again: a stopped worker's queue is taken over).
    pub lease: Duration,
    /// How long a batch may test before it is reaped (`FG-CI-0024`).
    pub test_timeout: Duration,
    /// The safety net of a queue whose train's pipeline runs
    /// (`merge_queue.waiting_safety_poll_ms`): the pipeline's end wakes the
    /// queue (plan 18 S3), this is the look when that wake is lost — and
    /// the look that notices what no sender announces (an entry whose
    /// merge request got a new head or was closed, a target that moved).
    pub poll: Duration,
    /// The safety net of a queue with nothing to do now — paused, or its
    /// entries held by an auto-merge emergency stop — and of a turn that
    /// found no queue due (`merge_queue.safety_poll_ms`).
    pub idle: Duration,
    /// The most changed paths read to find a migration (more: alone).
    pub max_paths: usize,
    /// The most the document lint of one train may take (plan 18 S1,
    /// `merge_queue.train_lint_budget_ms`); used when a lint is injected
    /// ([`MergeQueue::with_train_lint`]).
    pub train_lint_budget: Duration,
    /// The most entries of a batch whose verdict is in process — no
    /// `.forge-ci.yml` at the base or the train (plan 18 S7,
    /// `merge_queue.doc_batch_max`).
    pub doc_batch_max: usize,
    /// The most entries of a batch with a pipeline (plan 18 S7,
    /// `merge_queue.ci_batch_max`).
    pub ci_batch_max: usize,
    /// The most live batches of one queue (plan 18 S9,
    /// `merge_queue.speculation_depth`; 1: ADR-0030's one live batch).
    pub speculation_depth: usize,
    /// The train accumulation window of a document queue (ADR-0037
    /// Amendment 2026-11-29 f, `merge_queue.doc_train_window_ms`): within
    /// this long after this worker last built or landed a batch of the
    /// queue, a document batch is not built while fewer entries are queued
    /// than its bound (the step is `gathering`; the queue is due again when
    /// the window ends). Zero: built at once, as before.
    pub doc_train_window: Duration,
}

impl Default for QueueLimits {
    fn default() -> Self {
        Self {
            lease: Duration::from_secs(300),
            test_timeout: Duration::from_secs(2 * 3600),
            poll: Duration::from_secs(60),
            idle: Duration::from_secs(30),
            max_paths: 5000,
            train_lint_budget: Duration::from_secs(10),
            doc_batch_max: DEFAULT_DOC_BATCH,
            ci_batch_max: DEFAULT_CI_BATCH,
            speculation_depth: DEFAULT_SPECULATION,
            doc_train_window: Duration::ZERO,
        }
    }
}

/// What [`MergeQueue::build_train`] did: the step's report, and (a
/// document batch built on the target) the request id its same-step
/// verdict is logged under.
struct Built {
    report: TickReport,
    same_tick: Option<RequestId>,
}

impl From<TickReport> for Built {
    fn from(report: TickReport) -> Self {
        Self {
            report,
            same_tick: None,
        }
    }
}

/// What a landing measured before its records, for the
/// `forge.merge_queue.batch_landed` line (plan 18 S0; log fields only).
#[derive(Debug, Clone, Copy)]
struct LandClock {
    /// Waited for the repository's merge lock.
    lock_wait: Duration,
    /// When the lock was held.
    locked: Instant,
    /// The step's git processes when the lock was asked for.
    spawns_before: u64,
    /// The train's document lint before this landing (plan 18 S1): the
    /// whole time the gate waited for its answer. Zero when nothing was
    /// asked: no lint injected, or a recovery. For a train the lint does
    /// not apply to it is the time to find that out (the read of
    /// `.forge/repo.yml` and the list of the changed paths), not zero.
    lint: Duration,
}

impl LandClock {
    /// Starts when the merge lock is asked for.
    fn asked() -> (Instant, u64) {
        (Instant::now(), forge_git::scoped_git_spawns())
    }

    /// The lock is held now; `lint`: what the train's lint took.
    fn locked((asked, spawns_before): (Instant, u64), lint: Duration) -> Self {
        Self {
            lock_wait: asked.elapsed(),
            locked: Instant::now(),
            spawns_before,
            lint,
        }
    }
}

/// Whole milliseconds as a log field.
fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// What one tick did (the worker's log and the tests).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TickReport {
    pub queue_id: i64,
    /// `idle`, `paused`, `built`, `waiting`, `landed`, `bisected`,
    /// `removed`, `abandoned`, `reaped`, `raced`, `recovered`, `retry`
    /// (a landing to recover whose merge lock another worker holds),
    /// `gathering` (a document batch waits in its accumulation window,
    /// [`QueueLimits::doc_train_window`]).
    pub outcome: &'static str,
    pub batch_id: Option<i64>,
}

/// The merge queue's worker (module docs).
#[derive(Clone)]
pub struct MergeQueue {
    merger: Merger,
    limits: QueueLimits,
    worker: String,
    /// `forge/risk`'s rules on a merge result (M4 close).
    risk: Arc<dyn MergeResultAssessor>,
    /// The document lint of a train before it lands (plan 18 S1; `None`:
    /// the gate is off and trains land as before it existed).
    pub(super) train_lint: Option<Arc<dyn TrainDocLint>>,
    /// Consecutive failed merge result judgements per batch (this worker's;
    /// a worker that takes the queue over counts again from zero).
    failures: Arc<Mutex<HashMap<i64, u32>>>,
    /// Plan 18 S10: the approval git reads of each built batch's members
    /// (batch → entry → reads at the member's head into the batch's base),
    /// read at the build so the landing needs no git for them. This
    /// worker's own: a landing that finds none reads them under the lock.
    ahead: Arc<Mutex<BTreeMap<i64, ReadAhead>>>,
    /// ADR-0037 Amendment 2026-11-29 f: document queue → when this worker
    /// last built or landed one of its batches (its accumulation window's
    /// start; a CI queue has none).
    /// This worker's own and a hint only: another worker's queue, or a
    /// restart, builds at once.
    trains_at: Arc<Mutex<HashMap<i64, Instant>>>,
    /// Tests only: stop a landing right after the target moved, as a
    /// worker that died there would (the recovery's test).
    crash_after_cas: bool,
    /// Tests only: see [`AfterFence`].
    after_fence: Option<AfterFence>,
}

impl std::fmt::Debug for MergeQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MergeQueue")
            .field("worker", &self.worker)
            .field("limits", &self.limits)
            .finish_non_exhaustive()
    }
}

/// The one-line `reason` of a refusal (its own when it is a plain word).
fn reason_of(e: &ForgeError) -> String {
    e.context()
        .iter()
        .find(|(k, _)| *k == "reason")
        .map(|(_, v)| v.clone()) // clone: the row keeps its own copy
        .filter(|v| {
            !v.is_empty()
                && v.len() <= 64
                && v.bytes().next().is_some_and(|b| b.is_ascii_lowercase())
                && v.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        })
        .unwrap_or_else(|| "refused".to_owned())
}

/// How a train step could not be built for an entry.
enum StepRefused {
    /// Removed with this reason and code; the train goes on without it.
    Remove(&'static str, ErrorCode),
}

impl MergeQueue {
    /// A worker named `worker` (its lease owner) on `merger`'s database,
    /// git and storage; `risk` judges the merge results of auto-merge
    /// entries (forge-checks' `Risk`).
    pub fn new(
        merger: Merger,
        worker: impl Into<String>,
        risk: Arc<dyn MergeResultAssessor>,
    ) -> Self {
        Self {
            merger,
            limits: QueueLimits::default(),
            worker: worker.into(),
            risk,
            train_lint: None,
            failures: Arc::new(Mutex::new(HashMap::new())),
            ahead: Arc::new(Mutex::new(BTreeMap::new())),
            trains_at: Arc::new(Mutex::new(HashMap::new())),
            crash_after_cas: false,
            after_fence: None,
        }
    }

    /// Lint every train's documents before it lands (plan 18 S1, ADR-0037
    /// (b)): forge-checks' `TrainLint`, within
    /// [`QueueLimits::train_lint_budget`]. Without it no train is linted
    /// (the behavior before the gate — `forge serve`'s switch is
    /// `merge_queue.train_lint_budget_ms = 0`).
    #[must_use]
    pub fn with_train_lint(mut self, lint: Arc<dyn TrainDocLint>) -> Self {
        self.train_lint = Some(lint);
        self
    }

    /// Whether trains are linted before they land
    /// ([`MergeQueue::with_train_lint`]).
    pub fn lints_trains(&self) -> bool {
        self.train_lint.is_some()
    }

    /// Tests only: see [`AfterFence`].
    #[doc(hidden)]
    #[must_use]
    pub fn with_after_fence(mut self, hook: AfterFence) -> Self {
        self.after_fence = Some(hook);
        self
    }

    /// Count one more failed judgement of `batch` (the count now).
    fn failed_once(&self, batch: i64) -> u32 {
        let mut map = match self.failures.lock() {
            Ok(map) => map,
            // A panic while counting: the counts start over.
            Err(poisoned) => poisoned.into_inner(),
        };
        let n = map.entry(batch).or_insert(0);
        *n += 1;
        *n
    }

    fn judged(&self, batch: i64) {
        let mut map = match self.failures.lock() {
            Ok(map) => map,
            Err(poisoned) => poisoned.into_inner(),
        };
        map.remove(&batch);
    }

    /// Plan 18 S10: keep `reads` for `batch`'s landing (the oldest batches
    /// beyond [`READ_AHEAD_BATCHES`] are forgotten: a batch that ended
    /// without landing never takes its reads).
    fn keep_read_ahead(&self, batch: i64, reads: ReadAhead) {
        let mut map = match self.ahead.lock() {
            Ok(map) => map,
            Err(poisoned) => poisoned.into_inner(),
        };
        map.insert(batch, reads);
        while map.len() > READ_AHEAD_BATCHES {
            map.pop_first();
        }
    }

    /// The reads kept for `batch` (empty: none).
    fn take_read_ahead(&self, batch: i64) -> ReadAhead {
        let mut map = match self.ahead.lock() {
            Ok(map) => map,
            Err(poisoned) => poisoned.into_inner(),
        };
        map.remove(&batch).unwrap_or_default()
    }

    /// ADR-0037 Amendment 2026-11-29 f: this worker built a document batch
    /// of `queue` now (`opens`) or landed one of its batches: the queue's
    /// accumulation window starts again. A landing only restarts a window a
    /// document build opened (a CI queue never has one).
    fn window_from_now(&self, queue: i64, opens: bool) {
        let window = self.limits.doc_train_window;
        if window.is_zero() {
            return;
        }
        let mut map = match self.trains_at.lock() {
            Ok(map) => map,
            Err(poisoned) => poisoned.into_inner(),
        };
        match map.get_mut(&queue) {
            Some(at) => *at = Instant::now(),
            None if opens => {
                map.insert(queue, Instant::now());
            }
            None => {}
        }
        // Forget the queues long past their window (a worker serves many);
        // a build's own landing comes well within this.
        let keep = window.saturating_add(WINDOW_KEPT);
        map.retain(|_, at| at.elapsed() < keep);
    }

    /// What is left of `queue`'s accumulation window (`None`: no window —
    /// it is off, it ended, or this worker built or landed nothing of the
    /// queue lately).
    fn window_left(&self, queue: i64) -> Option<Duration> {
        let window = self.limits.doc_train_window;
        if window.is_zero() {
            return None;
        }
        let map = match self.trains_at.lock() {
            Ok(map) => map,
            Err(poisoned) => poisoned.into_inner(),
        };
        let left = window.checked_sub(map.get(&queue)?.elapsed())?;
        (!left.is_zero()).then_some(left)
    }

    /// Tests only: every landing stops right after its compare-and-swap
    /// (`FG-SYS-0001 reason=test_crash_after_cas`), leaving the batch
    /// `landing` with its attempts `executing` for the recovery.
    #[doc(hidden)]
    #[must_use]
    pub fn with_crash_after_cas(mut self) -> Self {
        self.crash_after_cas = true;
        self
    }

    #[must_use]
    pub fn with_limits(mut self, limits: QueueLimits) -> Self {
        self.limits = limits;
        self
    }

    pub fn limits(&self) -> QueueLimits {
        self.limits
    }

    /// Claim one due queue, do one step, release it (module docs). `None`:
    /// no queue to work now. A failure is returned after the lease is
    /// released (the queue is tried again after at most [`RETRY`]).
    pub async fn tick(&self) -> Result<Option<TickReport>, ForgeError> {
        Ok(self.tick_timed().await?.map(|(report, _)| report))
    }

    /// [`MergeQueue::tick`] with how long the queue had been claimable
    /// when it was claimed (the database's clock; `turn.rs` reports a
    /// missed wake with it).
    async fn tick_timed(&self) -> Result<Option<(TickReport, Duration)>, ForgeError> {
        let Some(claimed) = db::claim(&self.merger.db, &self.worker, self.limits.lease).await?
        else {
            return Ok(None);
        };
        // The step's git processes are counted apart from the requests
        // served at the same time (the `git_spawns` log fields). The count
        // is the spawns made on this task: work moved to another task and
        // reads served by a reused `cat-file --batch-command` process are
        // not in it (`forge_git::counting_spawns`).
        let stepped = forge_git::counting_spawns(self.step(&claimed)).await;
        // Plan 18 S3: the end of what a queue waits for is announced by
        // its sender (`forge_db::review::merge_queue`'s `wake.rs`), which
        // makes the queue due at once; these are the safety nets.
        let next_in = match &stepped {
            Ok(report) if report.outcome == "waiting" => self.limits.poll,
            Ok(report) if matches!(report.outcome, "paused" | "idle") => self.limits.idle,
            Ok(report) if report.outcome == "retry" => self.limits.poll.min(RETRY),
            // Due again when the window ends (an enqueue wakes it before).
            Ok(report) if report.outcome == "gathering" => {
                self.window_left(claimed.queue.id).unwrap_or(Duration::ZERO)
            }
            Ok(_) => Duration::ZERO,
            Err(_) => self.limits.poll.min(RETRY),
        };
        // Released due now: announced in the release's statement, so a
        // turn that is in a whole wait (it saw the lease) claims it.
        let released = db::release(&self.merger.db, &claimed, next_in).await;
        let report = stepped?;
        if released? == db::Released::LeaseLost {
            tracing::warn!(
                target: "forge_review",
                event = "forge.merge_queue.lease_lost",
                queue_id = claimed.queue.id,
                worker = %self.worker,
                outcome = report.outcome,
                "the queue's lease expired during the step; another worker owns it now"
            );
        }
        Ok(Some((report, claimed.ready_for)))
    }

    async fn step(&self, claimed: &Claimed) -> Result<TickReport, ForgeError> {
        let queue = &claimed.queue;
        let report = |outcome, batch_id| TickReport {
            queue_id: queue.id,
            outcome,
            batch_id,
        };
        let live = db::live_batches(&self.merger.db, queue.id).await?;
        let Some(batch) = live.first() else {
            if queue.paused {
                return Ok(report("paused", None));
            }
            return self.build(claimed, None).await;
        };
        let outcome = match batch.state {
            BatchState::Testing => self.poll_front(claimed, batch, &live).await?,
            BatchState::Landing => self.recover(claimed, batch).await?,
            BatchState::Landed | BatchState::Failed | BatchState::Abandoned => "idle",
        };
        // Plan 18 S9: behind a front that waits, the batches behind it are
        // looked at (one whose entry left is dropped, even when the chain
        // is full) and the next train is built. Depth 1: never.
        if outcome == "waiting" && self.limits.speculation_depth > 1 {
            if let Some(spec) = self.speculate(claimed, batch).await? {
                return Ok(spec);
            }
        }
        Ok(report(outcome, Some(batch.id)))
    }

    /// Plan 18 S9 (module docs): the live batches behind the waiting
    /// `front` lose the first whose entry left — taken out, closed, a new
    /// head (it and those behind it are dropped) — then one more batch is
    /// built on the deepest live train. A refused first entry stops the
    /// build each look (one train step per look) until the front lands or
    /// ends: it is never removed for a step on a speculative train.
    /// `None`: nothing changed (nothing to build) — the front's outcome
    /// stands.
    async fn speculate(
        &self,
        claimed: &Claimed,
        front: &StoredBatch,
    ) -> Result<Option<TickReport>, ForgeError> {
        let queue = &claimed.queue;
        let report = |outcome, batch_id| TickReport {
            queue_id: queue.id,
            outcome,
            batch_id,
        };
        let live = db::live_batches(&self.merger.db, queue.id).await?;
        let mut dropped = None;
        for behind in live.iter().skip(1) {
            let entries = db::batch_entries(&self.merger.db, behind.id).await?;
            let repo = match entries.first() {
                Some(entry) => self.repo_of(entry).await?,
                None => None,
            };
            let testing: Vec<StoredEntry> = entries
                .into_iter()
                .filter(|e| e.state == EntryState::Testing)
                .collect();
            // As the front's poll: an entry taken out, or whose merge
            // request was closed or got a new head (those leave the queue).
            let gone = if testing.len() == behind.size {
                self.left_the_queue(&testing).await?
            } else {
                Vec::new()
            };
            if testing.len() == behind.size && gone.is_empty() {
                continue;
            }
            let outcome = self
                .abandon(behind, BatchState::Testing, "entry_left", gone, None, repo)
                .await?;
            dropped = Some((outcome, behind.id));
            break;
        }
        let live = db::live_batches(&self.merger.db, queue.id).await?;
        let deepest = match live.last() {
            Some(deepest) if deepest.state == BatchState::Testing => deepest,
            // The front is no longer waiting, or it landed meanwhile.
            _ => return Ok(dropped.map(|(o, id)| report(o, Some(id)))),
        };
        if live.first().map(|b| b.id) != Some(front.id)
            || !builds_behind(
                live.len(),
                self.limits.speculation_depth,
                true,
                queue.paused,
            )
        {
            return Ok(dropped.map(|(o, id)| report(o, Some(id))));
        }
        let built = self.build(claimed, Some(deepest)).await?;
        Ok(match (built.outcome, dropped) {
            ("idle" | "gathering", Some((o, id))) => Some(report(o, Some(id))),
            ("idle" | "gathering", None) => None,
            _ => Some(built),
        })
    }

    /// Plan 18 S9 overlap (ADR-0037 Amendment 2026-11-29 b): the poll of
    /// the `front` of the chain `live`. A document front (no pipeline: its
    /// verdict is in process, so this poll lands it) with room behind the
    /// chain (`speculation_depth` > 1, not paused) has the next train built
    /// on the deepest live train at the same time, instead of after the
    /// landing. That build is the speculative one ([`Self::build`] with a
    /// parent: no entry is removed for a step on it), and `create_batch`
    /// keeps it only if, when it commits, its parent is still the deepest
    /// live batch (then a front that ends without landing ends it,
    /// `predecessor_failed`) or landed on its base (it is the front); a
    /// parent that ended any other way refuses it — its entries stay
    /// queued, in order. A failed build is logged with its code (the next
    /// step builds again); the poll's outcome is the step's.
    async fn poll_front(
        &self,
        claimed: &Claimed,
        front: &StoredBatch,
        live: &[StoredBatch],
    ) -> Result<&'static str, ForgeError> {
        let deepest = match live.last() {
            Some(deepest) if self.overlaps(claimed, front, live).await? => deepest,
            _ => return self.poll(claimed, front).await,
        };
        // Its own spawn count: the landing's `git_spawns` stays its own.
        let behind = forge_git::counting_spawns(self.build_train(claimed, Some(deepest)));
        let (polled, built) = tokio::join!(self.poll(claimed, front), behind);
        if let Err(e) = built {
            telemetry::log_failure(
                &e.with_context("operation", "merge_queue_overlap_build")
                    .with_context("queue_id", claimed.queue.id)
                    .with_context("queue_batch_id", front.id),
                &front.request_id,
            );
        }
        polled
    }

    /// Whether [`Self::poll_front`] builds behind `front` while it is
    /// polled: depth > 1, `front` is the testing front of `live` with room
    /// behind the chain, and its train has no pipeline (a document batch).
    async fn overlaps(
        &self,
        claimed: &Claimed,
        front: &StoredBatch,
        live: &[StoredBatch],
    ) -> Result<bool, ForgeError> {
        if self.limits.speculation_depth <= 1
            || front.state != BatchState::Testing
            || live.first().map(|b| b.id) != Some(front.id)
            || !builds_behind(
                live.len(),
                self.limits.speculation_depth,
                true,
                claimed.queue.paused,
            )
        {
            return Ok(false);
        }
        let verdict =
            db::train_pipeline(&self.merger.db, front.project_id, &front.train_sha).await?;
        Ok(verdict == TrainPipeline::None)
    }

    /// The repository of the queue's project (through an entry's merge
    /// request); `None`: the project is gone.
    async fn repo_of(&self, entry: &StoredEntry) -> Result<Option<RepoId>, ForgeError> {
        let Some(target) =
            forge_db::review::refresh_target(&self.merger.db, entry.merge_request).await?
        else {
            return Ok(None);
        };
        if !target.repository_ready {
            return Err(ForgeError::new(ErrorCode::RepositoryNotReady)
                .with_context("repo_id", target.repository.get())
                .with_context("queue_id", entry.queue_id));
        }
        Ok(Some(target.repository))
    }

    async fn read_tip(&self, repo: RepoId, name: &RefName) -> Result<Option<ObjectId>, ForgeError> {
        self.merger
            .git
            .read_ref(&self.merger.storage, repo, name, self.merger.timeouts.read)
            .await
    }

    /// Remove a queued entry the worker cannot batch, and log it.
    async fn drop_queued(
        &self,
        entry: &StoredEntry,
        reason: &str,
        code: ErrorCode,
    ) -> Result<(), ForgeError> {
        if db::remove_queued(&self.merger.db, entry.id, reason, code).await? {
            log_removed(entry, None, reason, code, &entry.request_id);
            if code == ErrorCode::MergeRequestConflict {
                // Plan 18 S4: a carried-forward "mergeable" the train just
                // disproved is replaced by a computed answer.
                self.merger
                    .recompute_carried(entry.merge_request, &entry.request_id)
                    .await;
            }
        }
        Ok(())
    }

    // ── building a batch ──

    /// Build a batch on the target's tip (`on` is `None`: the queue has no
    /// live batch), or — plan 18 S9 — on the train of `on`, the deepest
    /// live batch (one deeper; no same-tick verdict: only the front is
    /// decided). A document batch on the target goes on to its verdict in
    /// this step ([`Self::build_train`], then [`Self::poll_front`]).
    async fn build(
        &self,
        claimed: &Claimed,
        on: Option<&StoredBatch>,
    ) -> Result<TickReport, ForgeError> {
        let built = self.build_train(claimed, on).await?;
        let Some(request_id) = built.same_tick else {
            return Ok(built.report);
        };
        let queue = &claimed.queue;
        let report = |outcome, batch_id| TickReport {
            queue_id: queue.id,
            outcome,
            batch_id,
        };
        let Some(batch) = built.report.batch_id else {
            return Ok(built.report);
        };
        // Plan 18 S7 (ADR-0037 (b) 6): no pipeline to wait for — the
        // verdict is in process, so this tick goes on to it (the testing
        // step: entries and target read again, the lint, the merge result,
        // the landing). The build is reported (`batch_built`) whatever
        // follows: a failure of this testing step is logged here with its
        // code and the batch's request id, and the tick answers `retry` —
        // the batch stays `testing` (or `landing`, after the swap) and the
        // queue is looked at again within [`RETRY`], as after a failed step.
        let Some(stored) = db::batch(&self.merger.db, batch).await? else {
            return Ok(report("built", Some(batch)));
        };
        // Plan 18 S9 overlap: at depth > 1 the next train is built while
        // this one lands.
        match self
            .poll_front(claimed, &stored, std::slice::from_ref(&stored))
            .await
        {
            Ok(outcome) => Ok(report(outcome, Some(batch))),
            Err(e) => {
                telemetry::log_failure(
                    &e.with_context("operation", "merge_queue_same_tick")
                        .with_context("queue_id", queue.id)
                        .with_context("queue_batch_id", batch),
                    &request_id,
                );
                Ok(report("retry", Some(batch)))
            }
        }
    }

    /// The build of [`Self::build`] without the same-step verdict: the
    /// batch is written (`batch_built`), and `same_tick` is its request id
    /// when its verdict is in process and it is the front (built on the
    /// target). [`Self::poll_front`] builds behind a landing front with
    /// this alone (a build on a parent never goes on to a verdict).
    async fn build_train(
        &self,
        claimed: &Claimed,
        on: Option<&StoredBatch>,
    ) -> Result<Built, ForgeError> {
        let (started, spawns_before) = (Instant::now(), forge_git::scoped_git_spawns());
        let queue = &claimed.queue;
        let report = |outcome, batch_id| TickReport {
            queue_id: queue.id,
            outcome,
            batch_id,
        };
        let queued = db::entries(&self.merger.db, queue.id, &[EntryState::Queued]).await?;
        let Some(first) = queued.first() else {
            return Ok(report("idle", None).into());
        };
        // ADR-0037 Amendment 2026-11-29 f: right after this worker built or
        // landed a document batch of the queue (only those open a window),
        // the next one waits for more entries — fewer landings, fewer stale
        // mergeability answers behind them — unless a whole document batch
        // is already queued. Asked before any git or write: the entries stay
        // queued, in order, and the step costs one read of them.
        let doc_bound = batch_bound(
            queue.batch_limit,
            true,
            self.limits.doc_batch_max,
            self.limits.ci_batch_max,
        );
        if queued.len() < doc_bound {
            if let Some(left) = self.window_left(queue.id) {
                tracing::debug!(
                    target: "forge_review",
                    event = "forge.merge_queue.train_gathering",
                    queue_id = queue.id,
                    queued = queued.len(),
                    batch_bound = doc_bound,
                    window_left_ms = millis(left),
                    depth = on.map_or(1, |b| b.depth + 1),
                );
                return Ok(report("gathering", None).into());
            }
        }
        let Some(repo) = self.repo_of(first).await? else {
            return Ok(report("idle", None).into());
        };
        let base = match on {
            // Plan 18 S9: on the deepest live train (the target's tip is the
            // front's to check).
            Some(parent) => parent.train_sha.clone(), // clone: the train grows from it
            None => {
                let Some(tip) = self.read_tip(repo, &queue.target_branch).await? else {
                    for entry in &queued {
                        self.drop_queued(
                            entry,
                            "target_missing",
                            ErrorCode::MergeQueueEntryRefused,
                        )
                        .await?;
                    }
                    return Ok(report("removed", None).into());
                };
                tip
            }
        };
        // Plan 18 S7: a base without a CI definition may start a document
        // batch (checked again at the train's tip below). A read that fails
        // counts as a definition: the smaller bound.
        let request_id = RequestId::generate();
        let base_defined = self.train_has_definition(repo, &base, &request_id).await;
        let limit = batch_bound(
            queue.batch_limit,
            !base_defined,
            self.limits.doc_batch_max,
            self.limits.ci_batch_max,
        );
        // Plan 18 S10 leftover: the isolation diffs of the first entries in
        // one git (each entry not answered there is read alone below).
        // Boxed: the build's future stays small (the queue's tick runs on a
        // test thread's stack in debug builds).
        let isolation_paths = Box::pin(self.isolation_paths(repo, &base, &queued, limit)).await;
        let mut members: Vec<(StoredEntry, ObjectId, Option<Isolation>)> = Vec::new();
        let mut prev = base.clone(); // clone: the train grows from the base
        let mut removed = false;
        // Entries a step refused, with the train's length they were tried
        // on: removed only when that prefix stays in the batch (a document
        // batch cut back to the CI bound below keeps the others queued).
        let mut refused: Vec<(usize, &StoredEntry, &'static str, ErrorCode)> = Vec::new();
        // Plan 18 S10: each member's merge request, for its approval reads.
        let mut read_on: HashMap<i64, forge_db::review::StoredMergeRequest> = HashMap::new();
        for entry in &queued {
            if members.len() >= limit {
                break;
            }
            let Some(target) =
                forge_db::review::refresh_target(&self.merger.db, entry.merge_request).await?
            else {
                self.drop_queued(entry, "merge_request_gone", ErrorCode::NotFound)
                    .await?;
                removed = true;
                continue;
            };
            let mr = &target.merge_request;
            if mr.state != MergeRequestState::Open {
                self.drop_queued(entry, "not_open", ErrorCode::MergeQueueEntryRefused)
                    .await?;
                removed = true;
                continue;
            }
            if mr.head_sha.as_deref() != Some(entry.head_sha.as_str()) {
                self.drop_queued(entry, "head_changed", ErrorCode::HeadChanged)
                    .await?;
                removed = true;
                continue;
            }
            if mr.target_branch != queue.target_branch {
                self.drop_queued(entry, "retargeted", ErrorCode::MergeQueueEntryRefused)
                    .await?;
                removed = true;
                continue;
            }
            // M4 C9: the auto-merge principal's entry waits while an
            // emergency stop is on (it stays queued: paused) and leaves when
            // its project's mode no longer acts. People's entries go on.
            if entry.credential.is_auto_merge() {
                let auto =
                    forge_db::review::auto_merge::settings(&self.merger.db, entry.project_id)
                        .await?;
                let decided =
                    super::auto_proof(&self.merger.db, mr, &auto, Action::MergeRequestMerge).await;
                if let Err(e) = decided {
                    match super::auto_merge_paused(&e) {
                        // The emergency stop holds it: it stays queued.
                        Some("auto_merge_stopped") => continue,
                        Some(reason) => {
                            self.drop_queued(entry, reason, ErrorCode::MergeQueueEntryRefused)
                                .await?;
                            removed = true;
                            continue;
                        }
                        None if is_refusal(&e) => {
                            let reason = reason_of(&e);
                            self.drop_queued(entry, &reason, e.code()).await?;
                            removed = true;
                            continue;
                        }
                        None => return Err(e),
                    }
                }
            }
            let isolate = self
                .isolation(entry, repo, &base, isolation_paths.get(&entry.id))
                .await?;
            if isolate.is_some() && !members.is_empty() {
                break;
            }
            match self.train_step(entry, mr, repo, &prev).await? {
                Ok(commit) => {
                    prev = commit.clone(); // clone: the next step's parent
                    members.push((entry.clone(), commit, isolate)); // clone: the batch owns its view
                    read_on.insert(entry.id, mr.clone()); // clone: the read-ahead's view
                }
                // Plan 18 S9: a speculative train may still fail — the entry
                // is not removed for a step on it; the batch stops before it.
                Err(StepRefused::Remove(..)) if on.is_some() => break,
                Err(StepRefused::Remove(reason, code)) => {
                    refused.push((members.len(), entry, reason, code));
                    continue;
                }
            }
            if isolate.is_some() {
                break;
            }
        }
        let mut definition = self.train_has_definition(repo, &prev, &request_id).await;
        // Plan 18 S7: a train that brings a `.forge-ci.yml` in has a
        // pipeline after all — the CI bound applies (its first members).
        let ci_bound = self.limits.ci_batch_max.max(1);
        if definition && members.len() > ci_bound {
            members.truncate(ci_bound);
            if let Some((_, tip, _)) = members.last() {
                prev = tip.clone(); // clone: the shorter train's tip
            }
            definition = self.train_has_definition(repo, &prev, &request_id).await;
        }
        for (tried_on, entry, reason, code) in refused {
            if tried_on <= members.len() {
                self.drop_queued(entry, reason, code).await?;
                removed = true;
            }
        }
        if members.is_empty() {
            return Ok(report(if removed { "removed" } else { "idle" }, None).into());
        }
        self.move_train_ref(repo, queue.id, &prev).await?;
        // Merge load test 2026-11-17 (doc fast path): a train with no
        // `.forge-ci.yml` gets no pipeline job — the job would find no
        // definition and write nothing, and the verdict would read
        // `TrainPipeline::None` once it ran (ADR-0030 §5). Without the job
        // the verdict reads `None` at once; the landing's decision is the
        // same (a required `ci/pipeline` is missing either way).
        let pipeline = create_job(
            &PipelineRequest {
                project: queue.project_id,
                git_ref: queue.target_branch.clone(), // clone: the request owns its name
                sha: prev.clone(),                    // clone: as above
                source: Source::MergeQueue,
                merge_request: None,
                triggered_by: members.first().map(|(e, _, _)| e.enqueued_by),
            },
            request_id.clone(), // clone: the job keeps its origin
            None,
        )?;
        let new = NewBatch {
            queue: queue.id,
            project: queue.project_id,
            base: base.clone(),  // clone: the batch owns its ids
            train: prev.clone(), // clone: as above
            members: members
                .iter()
                .map(|(e, commit, isolate)| BatchMember {
                    entry: e.id,
                    train_sha: commit.clone(), // clone: as above
                    isolate: *isolate,
                })
                .collect(),
            request_id: request_id.clone(), // clone: the log line below
            deadline: self.limits.test_timeout,
            pipeline: definition.then_some(pipeline),
            parent: on.map(|b| b.id),
            max_depth: self.limits.speculation_depth,
        };
        let Some(batch) = db::create_batch(&self.merger.db, &new).await? else {
            return Ok(report("raced", None).into());
        };
        if !definition {
            self.window_from_now(queue.id, true);
        }
        let stepped: Vec<(&StoredEntry, &ObjectId)> =
            members.iter().map(|(e, commit, _)| (e, commit)).collect();
        Box::pin(self.read_ahead(batch, repo, (&base, &prev), &stepped, &read_on, &request_id))
            .await;
        let ids: Vec<String> = members.iter().map(|(e, _, _)| e.id.to_string()).collect();
        tracing::info!(
            target: "forge_review",
            event = "forge.merge_queue.batch_built",
            request_id = %request_id,
            queue_id = queue.id,
            batch_id = batch,
            project_id = queue.project_id.get(),
            target = queue.target_branch.as_str(),
            base_sha = base.as_str(),
            train_sha = prev.as_str(),
            size = members.len(),
            entries = %ids.join(","),
            isolate = members.first().and_then(|(_, _, i)| i.map(Isolation::as_str)),
            pipeline_job = definition,
            batch_bound = limit,
            // Plan 18 S9: one deeper than its parent (1: on the target).
            depth = on.map_or(1, |b| b.depth + 1),
            parent_batch_id = on.map(|b| b.id),
            // From the queued entries' read to the batch's row.
            build_ms = millis(started.elapsed()),
            git_spawns = forge_git::scoped_git_spawns().saturating_sub(spawns_before),
        );
        Ok(Built {
            report: report("built", Some(batch)),
            same_tick: (!definition && on.is_none()).then_some(request_id),
        })
    }

    /// Point `refs/merge-queue/<queue>/train` at `train` (compare-and-swap
    /// on what was read). Plan 18 S9 overlap: a landing that runs beside
    /// this build may delete the ref between the read and the swap (its
    /// train landed), so a refused swap reads again once; a second refusal
    /// is the build's error.
    async fn move_train_ref(
        &self,
        repo: RepoId,
        queue: i64,
        train: &ObjectId,
    ) -> Result<(), ForgeError> {
        let train_ref = forge_git::hidden_refs::merge_queue_train_ref(queue)?;
        let mut tries = 0;
        loop {
            tries += 1;
            let change = match self.read_tip(repo, &train_ref).await? {
                Some(old) if &old == train => return Ok(()),
                Some(old) => RefChange::Update {
                    name: train_ref.clone(), // clone: the change owns its name
                    new: train.clone(),      // clone: as above
                    old,
                },
                None => RefChange::Create {
                    name: train_ref.clone(), // clone: as above
                    new: train.clone(),      // clone: as above
                },
            };
            let moved = self
                .merger
                .git
                .update_refs(
                    &self.merger.storage,
                    repo,
                    &[change],
                    self.merger.timeouts.update_ref,
                )
                .await;
            match moved {
                Ok(_) => return Ok(()),
                // A refused compare-and-swap is git's exit status (a
                // timeout or a busy repository is the build's error now).
                Err(e) if tries < 2 && e.code() == ErrorCode::GitProcessFailed => {
                    tracing::debug!(
                        target: "forge_review",
                        event = "forge.merge_queue.train_ref_retry",
                        error_code = e.code().id(),
                        queue_id = queue,
                        train_sha = train.as_str(),
                    );
                }
                Err(e) => return Err(e.with_context("queue_id", queue)),
            }
        }
    }

    /// Plan 18 S10 (ADR-0037 (d) 5): the approval git reads of every
    /// member of the new `batch` — at the member's head into the batch's
    /// `base`, the pair its landing decides on — read now, outside the
    /// merge lock, within one [`crate::approvals::REQUEST_BUDGET`]. Only
    /// settled reads are kept (a timeout or a failed git is read again
    /// under the lock); a database failure is logged and nothing is kept
    /// for that member. The landing uses them only for the same shas.
    ///
    /// S10 leftover (ADR-0037 Amendment 2026-11-29 e): the train is walked
    /// once above its base (`rev-list --parents <train> <squash heads>
    /// ^<base>`): the approval ranges come from that walk, and the walk is
    /// kept for the landing's records (each step's commit list, each merge
    /// commit's range). The members' paths, trial merges and CODEOWNERS
    /// are read once for all ([`crate::approvals::ReviewGit::reads_many`]).
    async fn read_ahead(
        &self,
        batch: i64,
        repo: RepoId,
        (base, train): (&ObjectId, &ObjectId),
        members: &[(&StoredEntry, &ObjectId)],
        mrs: &HashMap<i64, forge_db::review::StoredMergeRequest>,
        request_id: &RequestId,
    ) {
        let review_git = crate::approvals::ReviewGit::new(
            self.merger.git.clone(),     // clone: Arc handles
            self.merger.storage.clone(), // clone: the root path
        );
        let deadline = Instant::now() + crate::approvals::REQUEST_BUDGET.0;
        let mut tips = vec![train.clone()]; // clone: the walk owns its tips
        tips.extend(
            members
                .iter()
                .filter(|(e, _)| e.method == MergeMethod::Squash)
                .map(|(e, _)| e.head_sha.clone()), // clone: as above
        );
        let walked = match self
            .merger
            .git
            .commit_graph(
                &self.merger.storage,
                repo,
                &tips,
                base,
                TRAIN_WALK_CAP,
                self.merger.timeouts.read,
            )
            .await
        {
            Ok(walked) => walked,
            Err(e) => {
                // Each range and record is asked of git alone.
                tracing::info!(
                    target: "forge_review",
                    event = "forge.merge_queue.train_walk_unread",
                    error_code = e.code().id(),
                    request_id = %request_id,
                    queue_batch_id = batch,
                    train_sha = train.as_str(),
                    error = %e,
                    "the train could not be walked once; its ranges and records are read one by one"
                );
                None
            }
        };
        let asked: Vec<(&StoredEntry, &forge_db::review::StoredMergeRequest)> = members
            .iter()
            .filter_map(|(entry, _)| mrs.get(&entry.id).map(|mr| (*entry, mr)))
            .collect();
        let mut kept = HashMap::with_capacity(asked.len());
        if let Some((first, _)) = asked.first() {
            let asker = crate::approvals::Asker {
                request_id,
                project: first.project_id,
                repo,
            };
            let pairs: Vec<(&forge_db::review::StoredMergeRequest, &ObjectId)> =
                asked.iter().map(|(e, mr)| (*mr, &e.head_sha)).collect();
            let reads = review_git
                .reads_many(
                    &self.merger.db,
                    asker,
                    &pairs,
                    base,
                    walked.as_ref(),
                    deadline,
                )
                .await;
            for ((entry, _), read) in asked.iter().zip(reads) {
                match read {
                    Ok(reads) if reads.settled() => {
                        kept.insert(entry.id, reads);
                    }
                    // Logged where git failed (`warn_unread`); read again.
                    Ok(_) => {}
                    Err(e) => telemetry::log_failure(
                        &e.with_context("operation", "merge_queue_read_ahead")
                            .with_context("queue_batch_id", batch)
                            .with_context("entry_id", entry.id),
                        request_id,
                    ),
                }
            }
        }
        self.keep_read_ahead(
            batch,
            ReadAhead {
                approvals: kept,
                walked: walked.map(Arc::new),
            },
        );
    }

    /// S10 leftover: the diffs [`Self::isolation`] reads — each entry's
    /// head against its merge base with `base` — of the first `limit`
    /// entries that are not fast-forwards, in one `diff-tree --stdin`.
    /// An entry without an answer here (no merge base, a failed read, or
    /// a failed batch: logged) is read alone by [`Self::isolation`],
    /// which then also answers its errors.
    async fn isolation_paths(
        &self,
        repo: RepoId,
        base: &ObjectId,
        queued: &[StoredEntry],
        limit: usize,
    ) -> HashMap<i64, ChangedPaths> {
        let git = &self.merger.git;
        let read = self.merger.timeouts.read;
        let asked: Vec<&StoredEntry> = queued
            .iter()
            .filter(|e| e.method != MergeMethod::FastForward)
            .take(limit)
            .collect();
        // The merge bases the prepare did not ask on this base (the target
        // moved since), from one walk where it decides them.
        let heads: Vec<ObjectId> = asked.iter().map(|e| e.head_sha.clone()).collect(); // clone: the walk owns its tips
        if let Err(e) = git
            .prime_merge_bases(
                &self.merger.storage,
                repo,
                base,
                &heads,
                TRAIN_WALK_CAP,
                read,
            )
            .await
        {
            tracing::info!(
                target: "forge_review",
                event = "forge.merge_queue.merge_bases_unwalked",
                error_code = e.code().id(),
                repo_id = repo.get(),
                base_sha = base.as_str(),
                error = %e,
                "the merge bases could not be walked at once; each is asked of git"
            );
        }
        let mut ids = Vec::new();
        let mut pairs = Vec::new();
        for entry in asked {
            // Asked again (and answered) by `isolation` when this fails.
            if let Ok(Some(merge_base)) = git
                .merge_base(&self.merger.storage, repo, base, &entry.head_sha, read)
                .await
            {
                ids.push(entry.id);
                pairs.push(PathPair::Commits {
                    old: merge_base,
                    new: entry.head_sha.clone(), // clone: the pair owns its ids
                });
            }
        }
        // One pair costs one git either way.
        if pairs.len() < 2 {
            return HashMap::new();
        }
        match git
            .changed_paths_batch(
                &self.merger.storage,
                repo,
                &pairs,
                self.limits.max_paths,
                read,
            )
            .await
        {
            Ok(paths) => ids.into_iter().zip(paths).collect(),
            Err(e) => {
                tracing::info!(
                    target: "forge_review",
                    event = "forge.merge_queue.isolation_batch_unread",
                    error_code = e.code().id(),
                    repo_id = repo.get(),
                    base_sha = base.as_str(),
                    error = %e,
                    "the isolation diffs could not be read at once; each entry is read alone"
                );
                HashMap::new()
            }
        }
    }

    /// Whether the train's commit has a root entry `.forge-ci.yml` (any
    /// kind: a directory or a link is the pipeline job's to judge, an
    /// `invalid` pipeline). A read that fails counts as `true` — the job
    /// is enqueued and decides as before; the failure is logged with its
    /// code (`forge.merge_queue.definition_unread`).
    async fn train_has_definition(
        &self,
        repo: RepoId,
        train: &ObjectId,
        request_id: &RequestId,
    ) -> bool {
        let read = self
            .merger
            .git
            .root_entry(
                &self.merger.storage,
                repo,
                None,
                train,
                CI_DEFINITION,
                self.merger.timeouts.read,
            )
            .await;
        match read {
            Ok(entry) => entry.is_some(),
            Err(e) => {
                tracing::warn!(
                    target: "forge_review",
                    event = "forge.merge_queue.definition_unread",
                    error_code = e.code().id(),
                    request_id = %request_id,
                    repo_id = repo.get(),
                    train_sha = train.as_str(),
                    error = %e,
                    "could not read .forge-ci.yml at the train; its pipeline job decides"
                );
                true
            }
        }
    }

    /// Why `entry` must run alone (ADR-0030 §4): a fast-forward, a
    /// `forge/risk` stop on its head, or a migration in its diff (from the
    /// merge base with `base`; more paths than the bound, or a path that
    /// is no UTF-8, counts as one — fail closed).
    async fn isolation(
        &self,
        entry: &StoredEntry,
        repo: RepoId,
        base: &ObjectId,
        read: Option<&ChangedPaths>,
    ) -> Result<Option<Isolation>, ForgeError> {
        if entry.method == MergeMethod::FastForward {
            return Ok(Some(Isolation::FastForward));
        }
        let runs =
            forge_db::checks::runs_for(&self.merger.db, entry.project_id, &entry.head_sha).await?;
        let risk = CheckName::parse(forge_core::checks::RISK_CHECK).map_err(|_| {
            ForgeError::new(ErrorCode::Internal).with_context("reason", "risk_check_name")
        })?;
        // C9 review: a head forge/risk did not clear (a stop, an error, a
        // warning or a partial assessment) runs alone too.
        if runs.run(&entry.head_sha, &risk).is_some_and(|r| {
            r.conclusion.is_some() && r.conclusion != Some(CheckConclusion::Success)
        }) {
            return Ok(Some(Isolation::RiskStop));
        }
        let paths = match read {
            // S10 leftover: the same diff, read with the other entries'.
            Some(paths) => paths.clone(), // clone: the batch's answer stays for others
            None => {
                let git = &self.merger.git;
                let read = self.merger.timeouts.read;
                let merge_base = git
                    .merge_base(&self.merger.storage, repo, base, &entry.head_sha, read)
                    .await?;
                let Some(merge_base) = merge_base else {
                    return Ok(Some(Isolation::Migration));
                };
                git.changed_paths(
                    &self.merger.storage,
                    repo,
                    &merge_base,
                    &entry.head_sha,
                    self.limits.max_paths,
                    read,
                )
                .await?
            }
        };
        Ok(match paths {
            ChangedPaths::Complete(paths) => paths
                .iter()
                .any(|p| forge_core::risk::is_migration_path(p))
                .then_some(Isolation::Migration),
            ChangedPaths::TooMany | ChangedPaths::NonUtf8 => Some(Isolation::Migration),
        })
    }

    /// The train's next commit: `entry` merged on `prev` as its method
    /// merges (the merge job's identities and the frozen message).
    async fn train_step(
        &self,
        entry: &StoredEntry,
        mr: &forge_db::review::StoredMergeRequest,
        repo: RepoId,
        prev: &ObjectId,
    ) -> Result<Result<ObjectId, StepRefused>, ForgeError> {
        let git = &self.merger.git;
        let storage = &self.merger.storage;
        // Plan 16 §11.5 P4: an entry whose head pins a community part
        // leaves the queue while the instance forbids them.
        match super::super::community::refuse_forbidden_community(
            &self.merger.db,
            (git, storage),
            repo,
            &entry.head_sha,
            self.merger.timeouts.read,
        )
        .await
        {
            Ok(()) => {}
            Err(e) if is_refusal(&e) => {
                return Ok(Err(StepRefused::Remove(
                    "community_parts_disabled",
                    e.code(),
                )))
            }
            Err(e) => return Err(e),
        }
        match entry.method {
            MergeMethod::FastForward => {
                if prev == &entry.head_sha {
                    return Ok(Err(StepRefused::Remove(
                        "nothing_to_merge",
                        ErrorCode::MergeBlocked,
                    )));
                }
                let ff = git
                    .is_ancestor(
                        storage,
                        repo,
                        prev,
                        &entry.head_sha,
                        self.merger.timeouts.read,
                    )
                    .await?;
                if ff {
                    Ok(Ok(entry.head_sha.clone())) // clone: the train's step is the head
                } else {
                    Ok(Err(StepRefused::Remove(
                        "ff_not_possible",
                        ErrorCode::MergeBlocked,
                    )))
                }
            }
            MergeMethod::MergeCommit | MergeMethod::Squash => {
                let merged = git
                    .merge_tree(
                        storage,
                        repo,
                        prev,
                        &entry.head_sha,
                        MergeTreeLimits::default(),
                    )
                    .await?;
                let tree = match merged {
                    MergeTree::Conflicted { .. } => {
                        return Ok(Err(StepRefused::Remove(
                            "conflict",
                            ErrorCode::MergeRequestConflict,
                        )))
                    }
                    MergeTree::Clean { tree } => tree,
                };
                let merger = account_commit_identity(&self.merger.db, entry.enqueued_by).await?;
                let (author, parents) = match entry.method {
                    MergeMethod::Squash => (
                        account_commit_identity(&self.merger.db, mr.author).await?,
                        vec![prev.clone()], // clone: the commit owns its parents
                    ),
                    MergeMethod::MergeCommit | MergeMethod::FastForward => (
                        merger.clone(), // clone: author and committer are both the merger
                        vec![prev.clone(), entry.head_sha.clone()],
                    ),
                };
                let commit = git
                    .commit_tree(
                        storage,
                        repo,
                        &NewCommit {
                            tree: &tree,
                            parents: &parents,
                            message: &entry.message,
                            author: &author,
                            committer: &merger,
                        },
                        self.merger.timeouts.commit,
                    )
                    .await;
                match commit {
                    Ok(commit) => Ok(Ok(commit)),
                    // An identity git would misread (FG-REVIEW-0012).
                    Err(e) if is_refusal(&e) => {
                        Ok(Err(StepRefused::Remove("identity_invalid", e.code())))
                    }
                    Err(e) => Err(e),
                }
            }
        }
    }

    // ── a testing batch ──

    async fn poll(
        &self,
        claimed: &Claimed,
        batch: &StoredBatch,
    ) -> Result<&'static str, ForgeError> {
        let entries = db::batch_entries(&self.merger.db, batch.id).await?;
        let testing: Vec<StoredEntry> = entries
            .into_iter()
            .filter(|e| e.state == EntryState::Testing)
            .collect();
        if testing.len() != batch.size {
            return self
                .abandon(
                    batch,
                    BatchState::Testing,
                    "entry_left",
                    Vec::new(),
                    None,
                    None,
                )
                .await;
        }
        let Some(first) = testing.first() else {
            return self
                .abandon(
                    batch,
                    BatchState::Testing,
                    "entry_left",
                    Vec::new(),
                    None,
                    None,
                )
                .await;
        };
        let Some(repo) = self.repo_of(first).await? else {
            return self
                .abandon(
                    batch,
                    BatchState::Testing,
                    "project_gone",
                    Vec::new(),
                    None,
                    None,
                )
                .await;
        };
        let gone = self.left_the_queue(&testing).await?;
        if !gone.is_empty() {
            return self
                .abandon(
                    batch,
                    BatchState::Testing,
                    "entry_left",
                    gone,
                    None,
                    Some(repo),
                )
                .await;
        }
        let tip = self.read_tip(repo, &claimed.queue.target_branch).await?;
        if tip.as_ref() != Some(&batch.base_sha) {
            return self
                .abandon(
                    batch,
                    BatchState::Testing,
                    "target_moved",
                    Vec::new(),
                    None,
                    Some(repo),
                )
                .await;
        }
        let verdict =
            db::train_pipeline(&self.merger.db, batch.project_id, &batch.train_sha).await?;
        let status = match verdict {
            TrainPipeline::Planning => None,
            TrainPipeline::None => Some((None, PipelineStatus::Skipped)),
            TrainPipeline::Found { id, status } => Some((Some(id), status)),
        };
        match status {
            None | Some((_, PipelineStatus::Pending)) | Some((_, PipelineStatus::Running)) => {
                if batch.past_deadline {
                    return self
                        .reap(batch, &testing, status.and_then(|(id, _)| id), repo)
                        .await;
                }
                Ok("waiting")
            }
            Some((id, PipelineStatus::Failed))
            | Some((id, PipelineStatus::Invalid))
            | Some((id, PipelineStatus::Error))
            | Some((id, PipelineStatus::Canceled)) => {
                let status = status.map_or(PipelineStatus::Failed, |(_, s)| s);
                self.red(batch, &testing, id, status, repo).await
            }
            Some((id, green @ (PipelineStatus::Succeeded | PipelineStatus::Skipped))) => {
                let paused = db::queue_now(&self.merger.db, claimed.queue.id)
                    .await?
                    .is_some_and(|q| q.paused);
                if paused {
                    return Ok("paused");
                }
                // Plan 18 S1: the documents of the train's tree, before
                // anything else decides the landing. A train that cannot be
                // linted does not land.
                let lint = match self.train_lint_gate(batch, &testing, repo).await? {
                    train_lint::TrainLintGate::Land(took) => took,
                    train_lint::TrainLintGate::Ended(outcome) => return Ok(outcome),
                };
                // M4 close: the merge result of the auto-merge entries.
                let judged = self
                    .merge_result(batch, &testing, repo, &claimed.queue.target_branch)
                    .await;
                let decision = match judged {
                    Ok(decision) => {
                        self.judged(batch.id);
                        decision
                    }
                    Err(e) => {
                        let failures = self.failed_once(batch.id);
                        if failures < MERGE_RESULT_MAX_FAILURES {
                            return Err(e.with_context("merge_result_failures", failures));
                        }
                        self.judged(batch.id);
                        return self
                            .merge_result_unavailable(batch, &testing, repo, &e)
                            .await;
                    }
                };
                if decision != MergeResultDecision::Land {
                    return self
                        .merge_result_held(batch, &testing, repo, &decision)
                        .await;
                }
                // No pipeline row at all (no `.forge-ci.yml`): the landing's
                // decision finds `ci/pipeline` missing if it is required.
                let run = train_run(id.map(|_| green));
                self.land(claimed, batch, &testing, repo, run, lint).await
            }
        }
    }

    /// The entries of `testing` whose merge request no longer holds them
    /// (gone, not open, a new head), with the reason and code they leave
    /// with.
    async fn left_the_queue(
        &self,
        testing: &[StoredEntry],
    ) -> Result<Vec<(i64, String, ErrorCode)>, ForgeError> {
        let mut gone = Vec::new();
        for entry in testing {
            let target =
                forge_db::review::refresh_target(&self.merger.db, entry.merge_request).await?;
            let why = match target.as_ref().map(|t| &t.merge_request) {
                None => Some(("merge_request_gone", ErrorCode::NotFound)),
                Some(mr) if mr.state != MergeRequestState::Open => {
                    Some(("not_open", ErrorCode::MergeQueueEntryRefused))
                }
                Some(mr) if mr.head_sha.as_deref() != Some(entry.head_sha.as_str()) => {
                    Some(("head_changed", ErrorCode::HeadChanged))
                }
                Some(_) => None,
            };
            if let Some((reason, code)) = why {
                gone.push((entry.id, reason.to_owned(), code));
            }
        }
        Ok(gone)
    }

    /// `forge/risk`'s rules on every step of the train (module docs), in
    /// order, within [`MERGE_RESULT_BUDGET`] in all (`FG-WEB-0002
    /// operation=merge_result` past it); none when it holds no auto-merge
    /// entry (a person's merge is not stopped by auto-merge).
    async fn merge_result(
        &self,
        batch: &StoredBatch,
        testing: &[StoredEntry],
        repo: RepoId,
        target: &RefName,
    ) -> Result<MergeResultDecision, ForgeError> {
        if !testing.iter().any(|e| e.credential.is_auto_merge()) {
            return Ok(MergeResultDecision::Land);
        }
        let judged = tokio::time::timeout(
            MERGE_RESULT_BUDGET,
            self.merge_result_steps(batch, testing, repo, target),
        )
        .await;
        match judged {
            Ok(decision) => decision,
            Err(_) => Err(ForgeError::new(ErrorCode::RequestTimeout)
                .with_context("operation", "merge_result")
                .with_context("timeout_ms", MERGE_RESULT_BUDGET.as_millis())
                .with_context("queue_batch_id", batch.id)),
        }
    }

    async fn merge_result_steps(
        &self,
        batch: &StoredBatch,
        testing: &[StoredEntry],
        repo: RepoId,
        target: &RefName,
    ) -> Result<MergeResultDecision, ForgeError> {
        let mut results = Vec::with_capacity(testing.len());
        for entry in testing {
            let Some(result) = entry.train_sha.as_ref() else {
                return Err(ForgeError::new(ErrorCode::Internal)
                    .with_context("reason", "merge_queue_entry_without_train")
                    .with_context("entry_id", entry.id));
            };
            results.push(result.clone()); // clone: the train's steps, in order
        }
        // Plan 18 S7 (ADR-0037 (b) 7): one call for the whole train.
        let verdicts = self
            .risk
            .assess_train(TrainRange {
                project: batch.project_id,
                repo,
                target,
                base: &batch.base_sha,
                steps: &results,
            })
            .await?;
        if verdicts.len() != testing.len() {
            return Err(ForgeError::new(ErrorCode::Internal)
                .with_context("reason", "merge_result_verdicts_mismatch")
                .with_context("steps", testing.len())
                .with_context("verdicts", verdicts.len()));
        }
        let steps: Vec<ResultStep> = testing
            .iter()
            .zip(verdicts)
            .map(|(entry, risk)| ResultStep {
                auto: entry.credential.is_auto_merge(),
                risk,
            })
            .collect();
        let decision = merge_result_decision(&steps);
        tracing::info!(
            target: "forge_review",
            event = "forge.merge_queue.merge_result_assessed",
            request_id = %batch.request_id,
            queue_id = batch.queue_id,
            batch_id = batch.id,
            base_sha = batch.base_sha.as_str(),
            train_sha = batch.train_sha.as_str(),
            steps = steps.len(),
            decision = match decision {
                MergeResultDecision::Land => "land",
                MergeResultDecision::Stop { .. } => "stop",
                MergeResultDecision::Cut { .. } => "cut",
            },
        );
        Ok(decision)
    }

    /// The merge result could not be judged [`MERGE_RESULT_MAX_FAILURES`]
    /// times in a row (review MEDIUM): the auto-merge entries leave the
    /// queue (`FG-REVIEW-0026 reason=merge_result_unavailable`, logged once
    /// each with the last cause's code), the people's entries go back in
    /// order and land without them.
    async fn merge_result_unavailable(
        &self,
        batch: &StoredBatch,
        testing: &[StoredEntry],
        repo: RepoId,
        cause: &ForgeError,
    ) -> Result<&'static str, ForgeError> {
        let removed: Vec<(i64, String, ErrorCode)> = testing
            .iter()
            .filter(|e| e.credential.is_auto_merge())
            .map(|e| {
                (
                    e.id,
                    MERGE_RESULT_UNAVAILABLE.to_owned(),
                    ErrorCode::AutoMergeStopped,
                )
            })
            .collect();
        tracing::warn!(
            target: "forge_review",
            event = "forge.merge_queue.merge_result_unavailable",
            error_code = ErrorCode::AutoMergeStopped.id(),
            cause_code = cause.code().id(),
            error = %cause,
            request_id = %batch.request_id,
            queue_id = batch.queue_id,
            batch_id = batch.id,
            failures = MERGE_RESULT_MAX_FAILURES,
            removed = removed.len(),
            "the merge result could not be judged; its auto-merge entries leave the queue"
        );
        let detail = format!("cause={}", cause.code().id());
        let first_auto = testing.iter().find(|e| e.credential.is_auto_merge());
        self.abandon(
            batch,
            BatchState::Testing,
            MERGE_RESULT_UNAVAILABLE,
            removed,
            first_auto.map(|e| (e, detail)),
            Some(repo),
        )
        .await
    }

    /// The auto-merge settings read again after the fence, just before the
    /// target moves (review MEDIUM: a toggle committed while the batch was
    /// decided). `None`: the batch holds no auto-merge entry, or they may
    /// still land. `Some(None)`: an emergency stop (they wait, queued);
    /// `Some(Some(reason))`: the mode no longer acts or `full` is no longer
    /// allowed (they leave with `reason`).
    async fn auto_held_now(
        &self,
        batch: &StoredBatch,
        testing: &[StoredEntry],
    ) -> Result<Option<Option<&'static str>>, ForgeError> {
        if !testing.iter().any(|e| e.credential.is_auto_merge()) {
            return Ok(None);
        }
        let now = forge_db::review::auto_merge::settings(&self.merger.db, batch.project_id).await?;
        if now.stop().is_some() {
            return Ok(Some(None));
        }
        if !now.effective_mode().acts() {
            return Ok(Some(Some(if now.mode.acts() {
                "full_auto_not_allowed"
            } else {
                "auto_merge_off"
            })));
        }
        Ok(None)
    }

    /// A merge result that does not land (module docs): the auto-merge
    /// entry that brings the stop in leaves the queue (`FG-REVIEW-0026`,
    /// logged once at warn with its rule), or the batch is cut before it;
    /// the other entries go back in order.
    async fn merge_result_held(
        &self,
        batch: &StoredBatch,
        testing: &[StoredEntry],
        repo: RepoId,
        decision: &MergeResultDecision,
    ) -> Result<&'static str, ForgeError> {
        match *decision {
            MergeResultDecision::Stop { index, class, rule } => {
                let entry = testing.get(index).ok_or_else(|| {
                    ForgeError::new(ErrorCode::Internal)
                        .with_context("reason", "merge_result_index_out_of_batch")
                        .with_context("queue_batch_id", batch.id)
                })?;
                let removed = vec![(
                    entry.id,
                    merge_result_reason(class),
                    ErrorCode::AutoMergeStopped,
                )];
                let detail = format!(
                    "class={} rule={} step={}",
                    class.as_str(),
                    rule.unwrap_or("none"),
                    index + 1
                );
                self.abandon(
                    batch,
                    BatchState::Testing,
                    "merge_result_risk",
                    removed,
                    Some((entry, detail)),
                    Some(repo),
                )
                .await
            }
            MergeResultDecision::Cut { limit } => {
                let end = BatchEnd {
                    from: BatchState::Testing,
                    state: BatchState::Abandoned,
                    reason: "merge_result_cut",
                    error_code: None,
                    removed: Vec::new(),
                    reaped: false,
                    batch_limit: Some(limit),
                };
                if !self.end_chain(batch, &end, Some(repo)).await? {
                    return Ok("raced");
                }
                tracing::info!(
                    target: "forge_review",
                    event = "forge.merge_queue.batch_abandoned",
                    request_id = %batch.request_id,
                    queue_id = batch.queue_id,
                    batch_id = batch.id,
                    reason = "merge_result_cut",
                    next_batch_limit = limit,
                    train_sha = batch.train_sha.as_str(),
                );
                Ok("abandoned")
            }
            MergeResultDecision::Land => Ok("waiting"),
        }
    }

    /// Throw the batch away without a verdict, from `from` only (review
    /// HIGH 2: a `landing` batch is ended only under the merge lock, by the
    /// landing or the recovery); `removed` leave the queue (logged once, at
    /// warn, with their code and `context`), the rest go back in order. With
    /// `repo`, the train ref is deleted at the train.
    async fn abandon(
        &self,
        batch: &StoredBatch,
        from: BatchState,
        reason: &'static str,
        removed: Vec<(i64, String, ErrorCode)>,
        context: Option<(&StoredEntry, String)>,
        repo: Option<RepoId>,
    ) -> Result<&'static str, ForgeError> {
        let end = BatchEnd {
            from,
            state: BatchState::Abandoned,
            reason,
            error_code: None,
            removed,
            reaped: false,
            batch_limit: None,
        };
        if !self.end_chain(batch, &end, repo).await? {
            return Ok("raced");
        }
        {
            for (entry, why, code) in &end.removed {
                let (merge_request, detail) = match &context {
                    Some((e, detail)) if e.id == *entry => {
                        (Some(e.merge_request.get()), detail.as_str())
                    }
                    _ => (None, ""),
                };
                tracing::warn!(
                    target: "forge_review",
                    event = "forge.merge_queue.entry_removed",
                    error_code = code.id(),
                    request_id = %batch.request_id,
                    queue_id = batch.queue_id,
                    batch_id = batch.id,
                    entry_id = entry,
                    merge_request_id = merge_request,
                    reason = %why,
                    context = detail,
                    "a merge request left the merge queue"
                );
            }
            tracing::info!(
                target: "forge_review",
                event = "forge.merge_queue.batch_abandoned",
                request_id = %batch.request_id,
                queue_id = batch.queue_id,
                batch_id = batch.id,
                reason,
                depth = batch.depth,
                train_sha = batch.train_sha.as_str(),
            );
        }
        Ok("abandoned")
    }

    /// End `batch` as `end` says and, with it, every live batch behind it
    /// (plan 18 S9, [`db::end_batch_chain`]): each dropped one is logged
    /// once (`forge.merge_queue.batch_abandoned
    /// reason=predecessor_failed`), and with `repo` the train ref follows
    /// the chain (deleted when nothing is live, else moved back to the
    /// deepest live train). `false`: another worker moved the batch.
    pub(super) async fn end_chain(
        &self,
        batch: &StoredBatch,
        end: &BatchEnd,
        repo: Option<RepoId>,
    ) -> Result<bool, ForgeError> {
        let Some(ended) = db::end_batch_chain(&self.merger.db, batch.id, end).await? else {
            return Ok(false);
        };
        for gone in &ended.dropped {
            tracing::info!(
                target: "forge_review",
                event = "forge.merge_queue.batch_abandoned",
                request_id = %gone.request_id,
                queue_id = batch.queue_id,
                batch_id = gone.id,
                reason = PREDECESSOR_FAILED,
                depth = gone.depth,
                predecessor_batch_id = batch.id,
                predecessor_reason = end.reason,
                train_sha = gone.train_sha.as_str(),
            );
        }
        if let Some(repo) = repo {
            self.retire_chain(repo, batch, &ended).await;
        }
        Ok(true)
    }

    /// The train ref after `batch` (and the batches behind it) ended: it
    /// was at the deepest of them; deleted there when the queue has no
    /// live batch (ADR-0030: [`Self::retire_train`]), else moved back to
    /// the deepest live train (plan 18 S9). A failure is logged with its
    /// code: the next build moves the ref, the maintenance sweep deletes a
    /// stale one.
    async fn retire_chain(&self, repo: RepoId, batch: &StoredBatch, ended: &EndedChain) {
        let at = ended
            .dropped
            .last()
            .map_or(&batch.train_sha, |d| &d.train_sha);
        let Some(live) = &ended.deepest_live else {
            return self.retire_train_at(repo, batch, at).await;
        };
        if live == at {
            return;
        }
        let name = match forge_git::hidden_refs::merge_queue_train_ref(batch.queue_id) {
            Ok(name) => name,
            Err(e) => {
                telemetry::log_failure(&e, &batch.request_id);
                return;
            }
        };
        // Review MEDIUM: the ref may be at a train no batch owns (a build
        // that raced after moving it), so it is read rather than assumed;
        // the update is still a compare-and-swap on what was read.
        let moved = match self.read_tip(repo, &name).await {
            Ok(Some(now)) if &now == live => Ok(()),
            Ok(now) => {
                let change = match now {
                    Some(old) => RefChange::Update {
                        name,
                        new: live.clone(), // clone: the change owns its ids
                        old,
                    },
                    None => RefChange::Create {
                        name,
                        new: live.clone(), // clone: as above
                    },
                };
                self.merger
                    .git
                    .update_refs(
                        &self.merger.storage,
                        repo,
                        &[change],
                        self.merger.timeouts.update_ref,
                    )
                    .await
                    .map(|_| ())
            }
            Err(e) => Err(e),
        };
        if let Err(e) = moved {
            tracing::warn!(
                target: "forge_review",
                event = "forge.merge_queue.train_ref_kept",
                error_code = e.code().id(),
                request_id = %batch.request_id,
                queue_id = batch.queue_id,
                batch_id = batch.id,
                train_sha = at.as_str(),
                "the train ref was not moved back to the deepest live train \
                 (the next build moves it)"
            );
        }
    }

    /// Delete `refs/merge-queue/<queue_id>/train` if it still points at
    /// `batch`'s train (a batch that ended; review MEDIUM). A failure is
    /// logged with its code: the maintenance sweep deletes it later.
    async fn retire_train(&self, repo: RepoId, batch: &StoredBatch) {
        self.retire_train_at(repo, batch, &batch.train_sha).await;
    }

    /// [`Self::retire_train`] at `at` (plan 18 S9: the deepest train of
    /// the chain that ended with `batch`).
    async fn retire_train_at(&self, repo: RepoId, batch: &StoredBatch, at: &ObjectId) {
        let name = match forge_git::hidden_refs::merge_queue_train_ref(batch.queue_id) {
            Ok(name) => name,
            Err(e) => {
                telemetry::log_failure(&e, &batch.request_id);
                return;
            }
        };
        let gone = [forge_git::MergeQueueRef {
            queue_id: batch.queue_id,
            name,
            at: at.clone(), // clone: the deletion owns its id
        }];
        let deleted = self
            .merger
            .git
            .delete_merge_queue_refs(
                &self.merger.storage,
                repo,
                &gone,
                self.merger.timeouts.update_ref,
            )
            .await;
        if let Err(e) = deleted {
            if self.train_moved_on(repo, batch, &gone[0].name, at).await {
                return;
            }
            // Already gone: nothing to do; any other failure is the sweep's.
            tracing::warn!(
                target: "forge_review",
                event = "forge.merge_queue.train_ref_kept",
                error_code = e.code().id(),
                request_id = %batch.request_id,
                queue_id = batch.queue_id,
                batch_id = batch.id,
                train_sha = at.as_str(),
                "the train ref was not deleted (the maintenance sweep deletes a stale one)"
            );
        }
    }

    /// Plan 18 S9 overlap: whether the train ref `name`, not deleted at
    /// `at`, was moved on by the next train — built on `at` while `batch`
    /// landed (`at` is an ancestor of where it points now). Such a ref is
    /// that train's (its batch may still be about to commit), so it is
    /// logged at debug, not as kept. `false`: still at `at`, gone, at a
    /// train not built on `at` (the sweep's, WARN), or not readable — the
    /// read's failure is logged with its code and the WARN follows.
    async fn train_moved_on(
        &self,
        repo: RepoId,
        batch: &StoredBatch,
        name: &RefName,
        at: &ObjectId,
    ) -> bool {
        let now = match self.read_tip(repo, name).await {
            Ok(Some(now)) if &now != at => now,
            Ok(_) => return false,
            Err(e) => {
                tracing::warn!(
                    target: "forge_review",
                    event = "forge.merge_queue.train_ref_unread",
                    error_code = e.code().id(),
                    request_id = %batch.request_id,
                    queue_id = batch.queue_id,
                    batch_id = batch.id,
                    train_sha = at.as_str(),
                    "the train ref could not be read after its deletion was refused"
                );
                return false;
            }
        };
        let built_on = self
            .merger
            .git
            .is_ancestor(
                &self.merger.storage,
                repo,
                at,
                &now,
                self.merger.timeouts.read,
            )
            .await;
        match built_on {
            Ok(true) => {
                tracing::debug!(
                    target: "forge_review",
                    event = "forge.merge_queue.train_ref_moved_on",
                    request_id = %batch.request_id,
                    queue_id = batch.queue_id,
                    batch_id = batch.id,
                    train_sha = at.as_str(),
                    now_sha = now.as_str(),
                );
                true
            }
            Ok(false) => false,
            Err(e) => {
                tracing::warn!(
                    target: "forge_review",
                    event = "forge.merge_queue.train_ref_unread",
                    error_code = e.code().id(),
                    request_id = %batch.request_id,
                    queue_id = batch.queue_id,
                    batch_id = batch.id,
                    train_sha = at.as_str(),
                    now_sha = now.as_str(),
                    "whether the train ref was moved on by the next train is not known"
                );
                false
            }
        }
    }

    async fn red(
        &self,
        batch: &StoredBatch,
        testing: &[StoredEntry],
        pipeline: Option<i64>,
        status: PipelineStatus,
        repo: RepoId,
    ) -> Result<&'static str, ForgeError> {
        let alone = testing.len() == 1;
        let removed: Vec<(i64, String, ErrorCode)> = if alone {
            testing
                .iter()
                .map(|e| {
                    (
                        e.id,
                        "checks_failed".to_owned(),
                        ErrorCode::MergeQueueChecksFailed,
                    )
                })
                .collect()
        } else {
            Vec::new()
        };
        let limit = bisected_limit(testing.len());
        let end = BatchEnd {
            from: BatchState::Testing,
            state: BatchState::Failed,
            reason: "checks_failed",
            error_code: Some(ErrorCode::MergeQueueChecksFailed),
            removed,
            reaped: false,
            batch_limit: (!alone).then_some(limit),
        };
        if !self.end_chain(batch, &end, Some(repo)).await? {
            return Ok("raced");
        }
        if alone {
            for entry in testing {
                log_removed(
                    entry,
                    Some((batch, pipeline, status)),
                    "checks_failed",
                    ErrorCode::MergeQueueChecksFailed,
                    &batch.request_id,
                );
            }
            return Ok("removed");
        }
        tracing::info!(
            target: "forge_review",
            event = "forge.merge_queue.batch_failed",
            error_code = ErrorCode::MergeQueueChecksFailed.id(),
            request_id = %batch.request_id,
            queue_id = batch.queue_id,
            batch_id = batch.id,
            size = testing.len(),
            next_batch_limit = limit,
            pipeline_id = pipeline,
            pipeline_status = status.as_str(),
            train_sha = batch.train_sha.as_str(),
        );
        Ok("bisected")
    }

    async fn reap(
        &self,
        batch: &StoredBatch,
        testing: &[StoredEntry],
        pipeline: Option<i64>,
        repo: RepoId,
    ) -> Result<&'static str, ForgeError> {
        let end = BatchEnd {
            from: BatchState::Testing,
            state: BatchState::Abandoned,
            reason: "timeout",
            error_code: Some(ErrorCode::MergeQueueStalled),
            removed: Vec::new(),
            reaped: true,
            batch_limit: None,
        };
        if !self.end_chain(batch, &end, Some(repo)).await? {
            return Ok("raced");
        }
        let entries: Vec<String> = testing.iter().map(|e| e.id.to_string()).collect();
        telemetry::log_failure(
            &ForgeError::new(ErrorCode::MergeQueueStalled)
                .with_context("operation", "merge_queue_reap")
                .with_context("queue_id", batch.queue_id)
                .with_context("batch_id", batch.id)
                .with_context("train_sha", batch.train_sha.as_str().to_owned())
                .with_context("deadline", batch.deadline_at.clone()) // clone: the context owns it
                .with_context(
                    "pipeline_id",
                    pipeline.map_or_else(|| "none".to_owned(), |id| id.to_string()),
                )
                .with_context("entries", entries.join(",")),
            &batch.request_id,
        );
        for entry in testing.iter().filter(|e| e.reaps + 1 >= MAX_REAPS) {
            log_removed(
                entry,
                None,
                "stalled",
                ErrorCode::MergeQueueStalled,
                &batch.request_id,
            );
        }
        Ok("reaped")
    }

    // ── landing ──

    async fn land(
        &self,
        claimed: &Claimed,
        batch: &StoredBatch,
        testing: &[StoredEntry],
        repo: RepoId,
        run: Option<CheckRun>,
        lint: Duration,
    ) -> Result<&'static str, ForgeError> {
        let asked = LandClock::asked();
        let mut lock =
            merges::lock_merges(&self.merger.db, repo, self.merger.timeouts.lock_wait).await?;
        let clock = LandClock::locked(asked, lint);
        let landed = self
            .land_locked(&mut lock, claimed, batch, testing, repo, run, clock)
            .await;
        lock.release().await;
        if matches!(landed, Ok("landed")) {
            self.window_from_now(claimed.queue.id, false);
        }
        landed
    }

    #[allow(clippy::too_many_arguments)] // the landing's inputs and its clock (log fields)
    async fn land_locked(
        &self,
        lock: &mut MergeLock,
        claimed: &Claimed,
        batch: &StoredBatch,
        testing: &[StoredEntry],
        repo: RepoId,
        run: Option<CheckRun>,
        clock: LandClock,
    ) -> Result<&'static str, ForgeError> {
        let target = &claimed.queue.target_branch;
        // Review MEDIUM: the emergency stop is read again under the lock.
        if db::queue_now(&self.merger.db, claimed.queue.id)
            .await?
            .is_some_and(|q| q.paused)
        {
            return Ok("paused");
        }
        let tip = self.read_tip(repo, target).await?;
        if tip.as_ref() != Some(&batch.base_sha) {
            return self
                .abandon(
                    batch,
                    BatchState::Testing,
                    "target_moved",
                    Vec::new(),
                    None,
                    Some(repo),
                )
                .await;
        }
        if !db::begin_landing(&self.merger.db, batch.id).await? {
            return Ok("raced");
        }
        let ctx = ChangeContext::new(Actor::System, batch.request_id.clone()); // clone: the context owns it
        let mut prev = batch.base_sha.clone(); // clone: the chain of the train
        let mut steps: Vec<(StoredEntry, QueueStep)> = Vec::with_capacity(testing.len());
        for entry in testing {
            let Some(train_sha) = entry.train_sha.clone() else {
                return Err(ForgeError::new(ErrorCode::Internal)
                    .with_context("reason", "merge_queue_entry_without_train")
                    .with_context("entry_id", entry.id));
            };
            let step = QueueStep {
                expected_old: prev.clone(), // clone: the step owns its ids
                new_sha: train_sha.clone(), // clone: as above
            };
            steps.push((entry.clone(), step)); // clone: the decision owns its view
            prev = train_sha;
        }
        // Review MEDIUM (git): the steps decided must chain to the tested
        // train exactly, or the target would move to something else.
        if prev != batch.train_sha {
            self.abandon(
                batch,
                BatchState::Landing,
                "train_mismatch",
                Vec::new(),
                None,
                Some(repo),
            )
            .await?;
            return Err(ForgeError::new(ErrorCode::Internal)
                .with_context("reason", "merge_queue_train_mismatch")
                .with_context("queue_batch_id", batch.id)
                .with_context("chained", prev.as_str().to_owned())
                .with_context("train_sha", batch.train_sha.as_str().to_owned()));
        }
        let ahead = self.take_read_ahead(batch.id);
        let decided = match self
            .decide_all(
                lock,
                &ctx,
                &steps,
                (batch, target),
                repo,
                (run, ahead.approvals),
            )
            .await
        {
            Ok(decided) => decided,
            Err((member, refusal)) => {
                let entry = member.and_then(|i| testing.get(i));
                return self.refused_landing(batch, repo, entry, refusal).await;
            }
        };
        // The fence: every attempt `executing` before the ref moves.
        for (_, attempt, _) in &decided {
            if !merges::fence_merge(&self.merger.db, attempt.id).await? {
                self.end_attempts(&decided, "queue_rebuild").await;
                return self
                    .abandon(
                        batch,
                        BatchState::Landing,
                        "landing_raced",
                        Vec::new(),
                        None,
                        Some(repo),
                    )
                    .await;
            }
        }
        if let Err(e) = lock.alive().await {
            self.end_attempts(&decided, "queue_rebuild").await;
            self.abandon(
                batch,
                BatchState::Landing,
                "landing_failed",
                Vec::new(),
                None,
                Some(repo),
            )
            .await?;
            return Err(e);
        }
        if let Some(hook) = &self.after_fence {
            hook().await;
        }
        // Review MEDIUM: the auto-merge settings again, after the fence and
        // before the target moves. Auto-merge entries never land past an
        // emergency stop or an allowance taken away; people's go back in
        // order and land in the next batch.
        let held = match self.auto_held_now(batch, testing).await {
            Ok(held) => held,
            Err(e) => {
                self.end_attempts(&decided, "queue_rebuild").await;
                self.abandon(
                    batch,
                    BatchState::Landing,
                    "landing_failed",
                    Vec::new(),
                    None,
                    Some(repo),
                )
                .await?;
                return Err(e);
            }
        };
        if let Some(why) = held {
            self.end_attempts(&decided, "queue_rebuild").await;
            let (reason, removed) = match why {
                None => ("auto_merge_stopped", Vec::new()),
                Some(reason) => (
                    "entry_refused",
                    testing
                        .iter()
                        .filter(|e| e.credential.is_auto_merge())
                        .map(|e| (e.id, reason.to_owned(), ErrorCode::MergeQueueEntryRefused))
                        .collect(),
                ),
            };
            return self
                .abandon(
                    batch,
                    BatchState::Landing,
                    reason,
                    removed,
                    None,
                    Some(repo),
                )
                .await;
        }
        let change = RefChange::Update {
            name: target.clone(),         // clone: the change owns its name
            new: batch.train_sha.clone(), // clone: as above
            old: batch.base_sha.clone(),  // clone: as above
        };
        let timeout = self.merger.bounded(self.merger.timeouts.update_ref, lock)?;
        let moved = self
            .merger
            .git
            .update_refs(&self.merger.storage, repo, &[change], timeout)
            .await;
        // Every outcome may have changed the ref: drop the browse caches.
        self.merger.invalidate(repo);
        if let Err(cause) = moved {
            let now = self.read_tip(repo, target).await?;
            if now.as_ref() != Some(&batch.train_sha) {
                self.end_attempts(&decided, "not_applied").await;
                let reason = if now.as_ref() == Some(&batch.base_sha) {
                    "landing_failed"
                } else {
                    "target_moved"
                };
                self.abandon(
                    batch,
                    BatchState::Landing,
                    reason,
                    Vec::new(),
                    None,
                    Some(repo),
                )
                .await?;
                if reason == "target_moved" {
                    return Ok("abandoned");
                }
                return Err(cause.with_context("queue_batch_id", batch.id));
            }
        }
        if self.crash_after_cas {
            return Err(ForgeError::new(ErrorCode::Internal)
                .with_context("reason", "test_crash_after_cas")
                .with_context("queue_batch_id", batch.id));
        }
        Box::pin(self.record_all(lock, batch, &decided, repo, clock, ahead.walked.as_deref()))
            .await?;
        Ok("landed")
    }

    /// Plan 18 S10 (ADR-0037 (d) 5): every member's landing decision and
    /// its `prepared` attempt. Under the merge lock: the merge requests
    /// (database), every source tip in ONE `for-each-ref`, the approval
    /// git facts the build read for the same (head, base) — read here only
    /// when it has none — and every decision in ONE transaction, each
    /// still `authorize()` for its own requester (`decide_queued`). `Err`:
    /// the member it is about (`None`: the batch's own read or
    /// transaction) and why; nothing was written.
    async fn decide_all(
        &self,
        lock: &MergeLock,
        ctx: &ChangeContext,
        steps: &[(StoredEntry, QueueStep)],
        (batch, queue_target): (&StoredBatch, &RefName),
        repo: RepoId,
        (run, mut read_ahead): (Option<CheckRun>, HashMap<i64, GitReads>),
    ) -> Result<Vec<(StoredEntry, StoredMerge, Subject)>, (Option<usize>, ForgeError)> {
        let mut mrs = Vec::with_capacity(steps.len());
        for (i, (entry, _)) in steps.iter().enumerate() {
            let target = forge_db::review::refresh_target(&self.merger.db, entry.merge_request)
                .await
                .map_err(|e| (Some(i), e))?;
            let Some(target) = target else {
                return Err((
                    Some(i),
                    ForgeError::new(ErrorCode::NotFound)
                        .with_context("resource", "merge_request")
                        .with_context("reason", "merge_request_gone"),
                ));
            };
            mrs.push(target.merge_request);
        }
        let names: Vec<RefName> = mrs.iter().map(|mr| mr.source_branch.clone()).collect(); // clone: the read owns its names
        let read = self
            .merger
            .bounded(self.merger.timeouts.read, lock)
            .map_err(|e| (None, e))?;
        let tips = self
            .merger
            .git
            .read_named_refs(&self.merger.storage, repo, &names, read)
            .await
            .map_err(|e| (None, e))?;
        let review_git = crate::approvals::ReviewGit::new(
            self.merger.git.clone(),     // clone: Arc handles
            self.merger.storage.clone(), // clone: the root path
        );
        let mut facts = Vec::with_capacity(steps.len());
        for (i, ((entry, _), mr)) in steps.iter().zip(&mrs).enumerate() {
            let asker = crate::approvals::Asker {
                request_id: &batch.request_id,
                project: entry.project_id,
                repo,
            };
            let left = self
                .merger
                .bounded(lock.left(), lock)
                .map_err(|e| (None, e))?;
            let mut budget = crate::approvals::Budget::until(
                std::time::Instant::now() + left,
                crate::approvals::JOB_CALLS,
            );
            // The reads hold for exactly the pair they were read for; the
            // source tip read above is checked against the head by the
            // decision (`source_moved`), the target against the base before.
            let ahead = read_ahead
                .remove(&entry.id)
                .filter(|r| r.head == entry.head_sha && r.tip == batch.base_sha);
            let approvals = match ahead {
                Some(reads) => {
                    crate::approvals::facts_from(&self.merger.db, asker, mr, reads, &budget).await
                }
                None => {
                    tracing::info!(
                        target: "forge_review",
                        event = "forge.merge_queue.approval_facts_read",
                        request_id = %batch.request_id,
                        queue_id = batch.queue_id,
                        batch_id = batch.id,
                        entry_id = entry.id,
                        "the approval git facts are read under the merge lock (none from the build)"
                    );
                    review_git
                        .facts(
                            &self.merger.db,
                            asker,
                            mr,
                            &entry.head_sha,
                            Some(&batch.base_sha),
                            &mut budget,
                        )
                        .await
                }
            }
            .map_err(|e| (Some(i), e))?;
            facts.push(Some(approvals));
        }
        let decided = merges::queue_merge_mrs_decided(&self.merger.db, ctx, steps, |i, gate| {
            let (Some((entry, _)), Some(mr), Some(approvals)) = (
                steps.get(i),
                mrs.get(i),
                facts.get_mut(i).and_then(Option::take),
            ) else {
                return Err(ForgeError::new(ErrorCode::Internal)
                    .with_context("reason", "merge_queue_member_facts_missing")
                    .with_context("member", i));
            };
            // Review MEDIUM (authz): the source tip and the approval facts
            // were read for the merge request as read before this
            // transaction; the one locked now must be that one.
            if let Some(stored) = &gate.facts.merge_request {
                if stored.source_branch != mr.source_branch || stored.author != mr.author {
                    return Err(super::super::request::head_changed(
                        "source_moved",
                        mr.source_branch.as_str(),
                        stored.source_branch.as_str(),
                    ));
                }
            }
            let asked = Asked {
                requested_by: entry.enqueued_by,
                head: &entry.head_sha,
                method: entry.method,
                target: queue_target,
                source_tip: tips.get(&mr.source_branch),
                target_tip: Some(&batch.base_sha),
                approvals,
            };
            let runs = TrainRuns {
                inner: &gate.check_runs,
                train: run,
            };
            let ff = (entry.method == MergeMethod::FastForward).then_some(true);
            decide_queued(
                gate,
                &asked,
                Some(super::super::evaluate::Mergeable::Clean),
                ff,
                &runs,
            )
        })
        .await
        .map_err(|r| (r.member, r.error))?;
        Ok(steps
            .iter()
            .zip(mrs)
            .zip(decided)
            .map(|(((entry, _), mr), (attempt, ()))| {
                (entry.clone(), attempt, Subject { mr, repo }) // clone: the record needs it
            })
            .collect())
    }

    /// A batched decision that did not pass (nothing was written): as a
    /// landing of one member at a time ended at its refusal — the batch
    /// abandoned, the refused member removed (with its reason and code)
    /// and the others back in order; an auto-merge stop holds them; a
    /// failure (not a refusal) is `landing_failed` and returned.
    async fn refused_landing(
        &self,
        batch: &StoredBatch,
        repo: RepoId,
        entry: Option<&StoredEntry>,
        refusal: ForgeError,
    ) -> Result<&'static str, ForgeError> {
        // M4 C9: an emergency stop turned on while the batch tested holds
        // the auto-merge entries (back in the queue, paused); a mode that
        // no longer acts removes it.
        match (super::auto_merge_paused(&refusal), entry) {
            (Some("auto_merge_stopped"), _) => {
                return self
                    .abandon(
                        batch,
                        BatchState::Landing,
                        "auto_merge_stopped",
                        Vec::new(),
                        None,
                        Some(repo),
                    )
                    .await;
            }
            (Some(reason), Some(entry)) => {
                let removed = vec![(
                    entry.id,
                    reason.to_owned(),
                    ErrorCode::MergeQueueEntryRefused,
                )];
                return self
                    .abandon(
                        batch,
                        BatchState::Landing,
                        "entry_refused",
                        removed,
                        None,
                        Some(repo),
                    )
                    .await;
            }
            (Some(_) | None, _) => {}
        }
        if let (true, Some(entry)) = (is_refusal(&refusal), entry) {
            let removed = vec![(entry.id, reason_of(&refusal), refusal.code())];
            let detail = refusal_context(&refusal);
            return self
                .abandon(
                    batch,
                    BatchState::Landing,
                    "entry_refused",
                    removed,
                    Some((entry, detail)),
                    Some(repo),
                )
                .await;
        }
        self.abandon(
            batch,
            BatchState::Landing,
            "landing_failed",
            Vec::new(),
            None,
            Some(repo),
        )
        .await?;
        Err(refusal)
    }

    /// End the attempts a failed landing wrote (never moved the ref).
    async fn end_attempts(&self, decided: &[(StoredEntry, StoredMerge, Subject)], reason: &str) {
        for (entry, attempt, _) in decided {
            let ended = merges::end_merge(
                &self.merger.db,
                attempt.id,
                &[MergeState::Prepared, MergeState::Executing],
                MergeState::Superseded,
                reason,
                None,
            )
            .await;
            if let Err(e) = ended {
                // The reconciliation settles a live attempt later (it asks git).
                telemetry::log_failure(
                    &e.with_context("operation", "merge_queue_end_attempt")
                        .with_context("merge_id", attempt.id)
                        .with_context("entry_id", entry.id),
                    &attempt.request_id,
                );
            }
        }
    }

    /// The normal merge record per entry, in train order (ADR-0030 §6.5),
    /// then the entries `merged` and the batch `landed`. Plan 18 S4: what
    /// the batch changed on the target is listed ONCE (base → train) and
    /// written into every entry's record — the first one the refresh
    /// handles carries the merge requests the whole batch cannot interact
    /// with to the train's tip, the others find them settled there.
    async fn record_all(
        &self,
        lock: &MergeLock,
        batch: &StoredBatch,
        decided: &[(StoredEntry, StoredMerge, Subject)],
        repo: RepoId,
        clock: LandClock,
        walked: Option<&CommitGraph>,
    ) -> Result<(), ForgeError> {
        let landed = match decided.first() {
            Some((_, attempt, _)) => {
                let moved = (&attempt.target_branch, &batch.base_sha, &batch.train_sha);
                self.merger
                    .landed_paths(lock, repo, moved, &batch.request_id)
                    .await
            }
            None => None,
        };
        // Plan 18 S10: every merge's record in ONE transaction (each the
        // record it writes alone, with its requester's context, in train
        // order); then each entry `merged`.
        let executing: Vec<StoredMerge> = decided
            .iter()
            .map(|(_, attempt, _)| StoredMerge {
                state: MergeState::Executing,
                ..attempt.clone() // clone: the executing view of the same attempt
            })
            .collect();
        let merges: Vec<(&StoredMerge, &Subject)> = executing
            .iter()
            .zip(decided.iter().map(|(_, _, subject)| subject))
            .collect();
        let ctx = ChangeContext::new(Actor::System, batch.request_id.clone()); // clone: the context owns it
        let reports = self
            .merger
            .record_many(lock, &merges, &ctx, landed.as_ref(), walked)
            .await;
        let mut failed: Option<ForgeError> = None;
        for ((entry, attempt, _), report) in decided.iter().zip(reports) {
            let report = match report {
                Ok(report) => report,
                Err(e) => {
                    // The first is the step's error; the others are logged
                    // with their code (the batch stays `landing` for its
                    // recovery, which records what is left).
                    match failed {
                        None => failed = Some(e),
                        Some(_) => telemetry::log_failure(
                            &e.with_context("operation", "merge_queue_record")
                                .with_context("entry_id", entry.id)
                                .with_context("queue_batch_id", batch.id),
                            &batch.request_id,
                        ),
                    }
                    continue;
                }
            };
            if !db::entry_merged(&self.merger.db, entry.id).await? {
                // Review MEDIUM: the merge is recorded (the merge request is
                // merged) but the entry was not `testing` with its attempt —
                // a broken invariant, logged with its code for a person.
                telemetry::log_failure(
                    &ForgeError::new(ErrorCode::Internal)
                        .with_context("reason", "merge_queue_entry_not_marked")
                        .with_context("entry_id", entry.id)
                        .with_context("merge_id", attempt.id)
                        .with_context("queue_batch_id", batch.id),
                    &batch.request_id,
                );
            }
            tracing::info!(
                target: "forge_review",
                event = "forge.merge_queue.entry_merged",
                request_id = %batch.request_id,
                queue_id = batch.queue_id,
                batch_id = batch.id,
                entry_id = entry.id,
                merge_id = attempt.id,
                merge_request_id = entry.merge_request.get(),
                outcome = report.outcome,
                new_sha = report.new_sha.as_ref().map(ObjectId::as_str),
            );
        }
        if let Some(e) = failed {
            return Err(e);
        }
        let left = db::batch_landed_chain(&self.merger.db, batch.id).await?;
        if left.is_none() {
            telemetry::log_failure(
                &ForgeError::new(ErrorCode::Internal)
                    .with_context("reason", "merge_queue_batch_not_landing")
                    .with_context("queue_batch_id", batch.id),
                &batch.request_id,
            );
        }
        // Plan 18 S9: a train behind this one (now the front) keeps the
        // ref — it points at the deepest train, this one its ancestor.
        if left.unwrap_or(0) == 0 {
            self.retire_train(repo, batch).await;
        }
        tracing::info!(
            target: "forge_review",
            event = "forge.merge_queue.batch_landed",
            request_id = %batch.request_id,
            queue_id = batch.queue_id,
            batch_id = batch.id,
            size = decided.len(),
            base_sha = batch.base_sha.as_str(),
            train_sha = batch.train_sha.as_str(),
            // The train's document lint before the landing (plan 18 S1; 0:
            // nothing was asked — the gate is off, or a recovery; a skipped
            // train: what it took to find that out).
            lint_ms = millis(clock.lint),
            lock_wait_ms = millis(clock.lock_wait),
            // Under the merge lock: the decisions, the compare-and-swap,
            // the records (a recovery: the records that were left).
            land_ms = millis(clock.locked.elapsed()),
            git_spawns = forge_git::scoped_git_spawns().saturating_sub(clock.spawns_before),
        );
        Ok(())
    }

    /// A batch left `landing` by a worker that stopped (ADR-0030 §14):
    /// under the merge lock, the target at the train records what is left;
    /// anything else ends the attempts and rebuilds.
    async fn recover(
        &self,
        claimed: &Claimed,
        batch: &StoredBatch,
    ) -> Result<&'static str, ForgeError> {
        let entries = db::batch_entries(&self.merger.db, batch.id).await?;
        let Some(first) = entries.first() else {
            return self
                .abandon(
                    batch,
                    BatchState::Landing,
                    "entry_left",
                    Vec::new(),
                    None,
                    None,
                )
                .await;
        };
        let Some(repo) = self.repo_of(first).await? else {
            return self
                .abandon(
                    batch,
                    BatchState::Landing,
                    "project_gone",
                    Vec::new(),
                    None,
                    None,
                )
                .await;
        };
        let asked = LandClock::asked();
        let lock = match merges::try_lock_merges(&self.merger.db, repo).await? {
            Some(lock) => lock,
            // A landing still runs (its worker holds the lock): later
            // (nothing announces the lock's release — a short retry).
            None => return Ok("retry"),
        };
        // A recovery lints nothing: the target already moved to the train.
        let clock = LandClock::locked(asked, Duration::ZERO);
        let settled = self
            .recover_locked(&lock, claimed, batch, &entries, repo, clock)
            .await;
        lock.release().await;
        settled
    }

    async fn recover_locked(
        &self,
        lock: &MergeLock,
        claimed: &Claimed,
        batch: &StoredBatch,
        entries: &[StoredEntry],
        repo: RepoId,
        clock: LandClock,
    ) -> Result<&'static str, ForgeError> {
        let tip = self.read_tip(repo, &claimed.queue.target_branch).await?;
        let mut attempts = Vec::new();
        // Review HIGH 1: every entry of the batch counts, whatever its state
        // now — an attempt that moved the target is recorded.
        for entry in entries {
            let attempt = match entry.merge_id {
                Some(id) => merges::merge_attempt(&self.merger.db, id).await?,
                None => None,
            };
            attempts.push((entry, attempt));
        }
        let landed = tip.as_ref() == Some(&batch.train_sha)
            && attempts.len() == batch.size
            && attempts.iter().all(|(_, a)| a.is_some());
        if !landed {
            for (entry, attempt) in &attempts {
                let Some(attempt) = attempt else { continue };
                let ended = merges::end_merge(
                    &self.merger.db,
                    attempt.id,
                    &[MergeState::Prepared, MergeState::Executing],
                    MergeState::Superseded,
                    "queue_rebuild",
                    None,
                )
                .await;
                if let Err(e) = ended {
                    telemetry::log_failure(
                        &e.with_context("operation", "merge_queue_end_attempt")
                            .with_context("entry_id", entry.id),
                        &batch.request_id,
                    );
                }
            }
            let reason = if tip.as_ref() == Some(&batch.base_sha) {
                "landing_interrupted"
            } else {
                "target_moved"
            };
            self.abandon(
                batch,
                BatchState::Landing,
                reason,
                Vec::new(),
                None,
                Some(repo),
            )
            .await?;
            return Ok("recovered");
        }
        self.merger.invalidate(repo);
        let mut decided = Vec::new();
        for (entry, attempt) in attempts {
            let Some(attempt) = attempt else { continue };
            if attempt.state == MergeState::Prepared
                && !merges::fence_merge(&self.merger.db, attempt.id).await?
            {
                return Ok("raced");
            }
            let subject = forge_db::review::refresh_target(&self.merger.db, entry.merge_request)
                .await?
                .map(|t| Subject {
                    mr: t.merge_request,
                    repo,
                });
            let Some(subject) = subject else { continue };
            if attempt.state == MergeState::Applied {
                let _marked = db::entry_merged(&self.merger.db, entry.id).await?;
                continue;
            }
            decided.push((entry.clone(), attempt, subject)); // clone: the record needs it
        }
        // A recovery reads every record of git (its build's walk may be
        // another worker's, or gone with a restart).
        self.record_all(lock, batch, &decided, repo, clock, None)
            .await?;
        Ok("recovered")
    }
}

fn log_removed(
    entry: &StoredEntry,
    pipeline: Option<(&StoredBatch, Option<i64>, PipelineStatus)>,
    reason: &str,
    code: ErrorCode,
    request_id: &RequestId,
) {
    tracing::warn!(
        target: "forge_review",
        event = "forge.merge_queue.entry_removed",
        error_code = code.id(),
        request_id = %request_id,
        queue_id = entry.queue_id,
        batch_id = pipeline.map(|(b, _, _)| b.id),
        entry_id = entry.id,
        merge_request_id = entry.merge_request.get(),
        reason,
        train_sha = pipeline.map(|(b, _, _)| b.train_sha.as_str()),
        pipeline_id = pipeline.and_then(|(_, id, _)| id),
        pipeline_status = pipeline.map(|(_, _, s)| s.as_str()),
    );
}

/// A refusal's context as one `key=value` line (the removal's log).
fn refusal_context(refusal: &ForgeError) -> String {
    refusal
        .context()
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(" ")
}
