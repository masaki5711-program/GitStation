//! The git (and push record) reads of one approval evaluation, under one
//! [`Budget`] (module docs of `approvals`).

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::hash::Hash;
use std::time::{Duration, Instant};

use forge_core::{ObjectId, RepoId};
use forge_db::review::{self, StoredMergeRequest};
use forge_db::Db;
use forge_errors::{ErrorCode, ForgeError};
use forge_git::batched::PathPair;
use forge_git::mergeability::{MergeTree, MergeTreeLimits};
use forge_git::review_inputs::{ChangedPaths, CodeownersFile};

use super::codeowners::{self, Codeowners, CodeownersError, Owner};
use super::committers;
use super::tip_chain::{ChainKey, TipChains};
use super::{
    warn_unread, Asker, Budget, ChangedPathsFact, CodeownersFact, Committers, GitFacts, OwnerRef,
    ReviewGit, SelectorTargets, MATCH_BUDGET, MAX_CHANGED_PATHS, READ_TIMEOUT,
};

/// The longest changed path evaluated (a CODEOWNERS line is at most 4 KiB):
/// longer is `changed_paths_unknown reason=path_too_long` (R5 re-review).
pub const MAX_PATH_BYTES: usize = 4096;

/// A git error's reason for an unknown fact.
fn git_reason(e: &ForgeError) -> &'static str {
    if e.code() == ErrorCode::GitTimeout {
        "timeout"
    } else {
        "git_failed"
    }
}

/// git's answer about the changed paths as the fact.
fn paths_fact(asker: Asker<'_>, mr: &StoredMergeRequest, paths: ChangedPaths) -> ChangedPathsFact {
    match paths {
        ChangedPaths::Complete(paths) => {
            // R5 re-review round 2: a path longer than a CODEOWNERS line
            // could hold is never matched; fail closed, once.
            if let Some(long) = paths.iter().find(|p| p.len() > MAX_PATH_BYTES) {
                let e = ForgeError::new(ErrorCode::GitOutputTooLarge)
                    .with_context("reason", "path_too_long")
                    .with_context("path_bytes", long.len())
                    .with_context("limit", MAX_PATH_BYTES);
                warn_unread(asker, mr, "changed_paths", &e);
                return ChangedPathsFact::Unknown("path_too_long");
            }
            ChangedPathsFact::Known(paths)
        }
        ChangedPaths::TooMany => ChangedPathsFact::Unknown("too_many_paths"),
        ChangedPaths::NonUtf8 => ChangedPathsFact::Unknown("non_utf8_path"),
    }
}

/// The budget ran out before a call (logged like a git timeout).
fn spent(asker: Asker<'_>, mr: &StoredMergeRequest, what: &'static str, reason: &'static str) {
    let e = ForgeError::new(ErrorCode::GitTimeout)
        .with_context("reason", "approval_budget")
        .with_context("detail", reason);
    warn_unread(asker, mr, what, &e);
}

/// The debug line of a range answered without its `rev-list`.
fn carried(
    asker: Asker<'_>,
    mr: &StoredMergeRequest,
    (head, tip): (&ObjectId, &ObjectId),
    how: &'static str,
    commits: usize,
) {
    tracing::debug!(
        target: "forge_review",
        event = "forge.review.range_carried",
        request_id = %asker.request_id,
        merge_request_id = mr.id.get(),
        head_sha = head.as_str(),
        tip_sha = tip.as_str(),
        how,
        commits,
        "the range answered from the target's chain of tips (no git started)"
    );
}

impl ReviewGit {
    /// The git facts of merge request `mr` at `head` into the target tip
    /// `target_tip` (`None`: the target branch is missing), every call
    /// within `budget`. Only the database is an error; every git failure
    /// or an exhausted budget is an unknown fact (module docs). Plan 18
    /// S10: [`ReviewGit::reads`] then [`ReviewGit::facts_from`].
    pub(crate) async fn facts(
        &self,
        db: &Db,
        asker: Asker<'_>,
        mr: &StoredMergeRequest,
        head: &ObjectId,
        target_tip: Option<&ObjectId>,
        budget: &mut Budget,
    ) -> Result<GitFacts, ForgeError> {
        let Some(tip) = target_tip else {
            // R5 re-review round 2: one warn for the evaluation that cannot
            // run (the target branch is gone).
            let e = ForgeError::new(ErrorCode::RepositoryPathNotResolved)
                .with_context("reason", "ref_not_found")
                .with_context("branch", "target_branch");
            warn_unread(asker, mr, "target_tip", &e);
            return Ok(GitFacts {
                committers: Committers::Unknown("target_missing"),
                changed: ChangedPathsFact::Unknown("target_missing"),
                codeowners: CodeownersFact::Invalid(CodeownersError::file("read_failed")),
                targets: SelectorTargets::default(),
            });
        };
        // Boxed: the reads' state stays off the caller's stack (the Windows
        // test thread; mistake-memory mk-20261129-4f2dfd).
        let reads = Box::pin(self.reads(db, asker, mr, head, tip, budget)).await?;
        facts_from(db, asker, mr, reads, budget).await
    }

    /// Plan 18 S10: the git half of [`ReviewGit::facts`] — every git call
    /// of the evaluation, a function of (`head`, `tip`) only (objects do
    /// not change), so a merge-queue build can read them before the
    /// landing, and the landing use them when its shas are the same.
    pub(crate) async fn reads(
        &self,
        db: &Db,
        asker: Asker<'_>,
        mr: &StoredMergeRequest,
        head: &ObjectId,
        tip: &ObjectId,
        budget: &mut Budget,
    ) -> Result<GitReads, ForgeError> {
        // ADR-0037 Amendment 2026-11-30 i: git's settled answers about
        // these very objects, kept by an earlier evaluation (the auto-merge
        // worker decides a merge request several times on one tip, and
        // again under the locks when it enqueues; the merge requests on
        // one tip share its CODEOWNERS). A miss reads git as before.
        let pair: PairKey = (asker.repo, head.clone(), tip.clone()); // clone: the key owns its ids
        let tip_key: TipKey = (asker.repo, tip.clone()); // clone: as above
        let (kept_pair, kept_codeowners) = {
            let kept = self.kept();
            (kept.pair(&pair), kept.codeowners(&tip_key))
        };
        let pair_kept = kept_pair.is_some();
        let codeowners_kept = kept_codeowners.is_some();
        let (changed, range) = match kept_pair {
            Some(answers) => answers,
            None => {
                // Load test 2026-11-19: the merge result the mergeability
                // check wrote for exactly (head, tip) is the trial merge's
                // tree as a commit (`refs/merge-requests/<iid>/merge`): its
                // paths against the tip are the paths the merge changes,
                // without a `merge-tree`.
                let stored = review::merge_result_of_read(db, mr.id, head, tip).await?;
                let changed = self
                    .changed(asker, mr, (head, tip), stored.as_ref(), budget)
                    .await;
                // ADR-0037 Amendment 2026-11-30 k: the head's range on an
                // earlier tip still answers when the target only moved
                // forward over none of its commits; else git, as before.
                // Boxed: its state stays off the caller's stack (the
                // Windows 1 MiB test thread; mistake-memory mk-20261129-4f2dfd).
                let carried = Box::pin(self.carried_range(asker, mr, head, tip, budget)).await;
                let range = match carried {
                    Some(range) => range,
                    None => self.range(asker, mr, head, tip, budget).await,
                };
                self.kept().keep_pair(pair, &changed, &range);
                (changed, range)
            }
        };
        let codeowners = match kept_codeowners {
            Some(read) => read,
            None => {
                let read = self.codeowners_read(asker, tip, budget).await;
                self.kept().keep_codeowners(tip_key, &read);
                read
            }
        };
        if pair_kept || codeowners_kept {
            tracing::debug!(
                target: "forge_review",
                event = "forge.review.approval_reads_kept",
                request_id = %asker.request_id,
                merge_request_id = mr.id.get(),
                repo_id = asker.repo.get(),
                head_sha = head.as_str(),
                tip_sha = tip.as_str(),
                pair_kept,
                codeowners_kept,
                "approval reads answered from the kept answers about the same objects"
            );
        }
        Ok(GitReads {
            head: head.clone(), // clone: the reads name their shas
            tip: tip.clone(),   // clone: as above
            changed,
            range,
            codeowners,
        })
    }

    /// The paths the merge changes on the target: the target tip against
    /// the trial merge's tree (R5 review: a criss-cross history has more
    /// than one merge base; the result of the merge is what lands).
    ///
    /// `stored`: the merge result recorded for exactly (`head`, `tip`) —
    /// a commit of the clean trial merge's tree on the tip (the same
    /// `merge-tree` of the same pair), so its paths against the tip are
    /// the same paths. Read when given; a read that fails (the commit was
    /// pruned) falls back to the trial merge, never to "unknown".
    async fn changed(
        &self,
        asker: Asker<'_>,
        mr: &StoredMergeRequest,
        (head, tip): (&ObjectId, &ObjectId),
        stored: Option<&ObjectId>,
        budget: &mut Budget,
    ) -> ChangedPathsFact {
        if let Some(result) = stored {
            let timeout = match budget.next() {
                Ok(t) => t,
                Err(reason) => {
                    spent(asker, mr, "changed_paths", reason);
                    return ChangedPathsFact::Unknown("timeout");
                }
            };
            // ADR-0037 Amendment 2026-11-30 k: through the long-lived
            // process when it answers (git's bytes), else git below.
            self.prime(asker.repo, (tip, result), timeout).await;
            // Review MEDIUM: git's read never past the evaluation's end.
            let timeout = timeout.min(budget.left());
            match self
                .git
                .changed_paths(
                    &self.storage,
                    asker.repo,
                    tip,
                    result,
                    MAX_CHANGED_PATHS,
                    timeout,
                )
                .await
            {
                Ok(paths) => return paths_fact(asker, mr, paths),
                Err(e) => tracing::info!(
                    target: "forge_review",
                    event = "forge.review.merge_result_unread",
                    error_code = e.code().id(),
                    request_id = %asker.request_id,
                    merge_request_id = mr.id.get(),
                    project_id = asker.project.get(),
                    result_sha = result.as_str(),
                    error = %e,
                    "the stored merge result could not be read; the trial merge is computed instead"
                ),
            }
        }
        let timeout = match budget.next() {
            Ok(t) => t,
            Err(reason) => {
                spent(asker, mr, "changed_paths", reason);
                return ChangedPathsFact::Unknown("timeout");
            }
        };
        let limits = MergeTreeLimits {
            timeout,
            ..MergeTreeLimits::default()
        };
        let tree = match self
            .git
            .merge_tree(&self.storage, asker.repo, tip, head, limits)
            .await
        {
            Ok(MergeTree::Clean { tree }) => tree,
            // A conflict blocks the merge on its own; what it would change
            // is not known.
            Ok(MergeTree::Conflicted { .. }) => return ChangedPathsFact::Conflict,
            Err(e) => {
                warn_unread(asker, mr, "merge_tree", &e);
                return ChangedPathsFact::Unknown(git_reason(&e));
            }
        };
        let timeout = match budget.next() {
            Ok(t) => t,
            Err(reason) => {
                spent(asker, mr, "changed_paths", reason);
                return ChangedPathsFact::Unknown("timeout");
            }
        };
        self.prime(asker.repo, (tip, &tree), timeout).await;
        let timeout = timeout.min(budget.left());
        match self
            .git
            .changed_paths(
                &self.storage,
                asker.repo,
                tip,
                &tree,
                MAX_CHANGED_PATHS,
                timeout,
            )
            .await
        {
            Ok(paths) => paths_fact(asker, mr, paths),
            Err(e) => {
                warn_unread(asker, mr, "changed_paths", &e);
                ChangedPathsFact::Unknown(git_reason(&e))
            }
        }
    }

    /// ADR-0037 Amendment 2026-11-30 k: the range of (`head`, `tip`)
    /// without its own `rev-list`, from the target's chain of tips
    /// (`tip_chain`, module docs there): the range git gave for `head` on
    /// an earlier tip of the chain, when no tip since added one of its
    /// commits; or `head` alone, for a head of one commit whose parent is
    /// in the chain at or before `tip` and which no tip added. A tip new
    /// to the chain costs one `rev-list <tip> ^<last>` (shared by every
    /// merge request on the branch). `None`: not answered (the caller reads
    /// the range from git as before) — and nothing is kept from a failed or
    /// timed-out read.
    async fn carried_range(
        &self,
        asker: Asker<'_>,
        mr: &StoredMergeRequest,
        head: &ObjectId,
        tip: &ObjectId,
        budget: &mut Budget,
    ) -> Option<RangeRead> {
        let key: ChainKey = (asker.repo, mr.target_branch.as_str().to_owned());
        // clone: the key owns its ids (the guard is dropped at the `;`: it
        // is taken again below)
        let latest = self.kept().latest_range(&(asker.repo, head.clone()));
        // Review MEDIUM: no git for the chain when nothing could use it.
        if latest.is_none() && self.browser.is_none() {
            return None;
        }
        self.chain_to(asker, mr, &key, tip, budget).await?;
        if let Some((from, commits)) = latest {
            let added = self
                .kept()
                .chains
                .added_between(&key, (&from, tip), &commits);
            if added == Some(false) {
                carried(asker, mr, (head, tip), "kept_range", commits.len());
                return Some(RangeRead::Commits(commits));
            }
        }
        let browser = self.browser.as_ref()?;
        let timeout = budget.left().min(READ_TIMEOUT);
        let parents = browser
            .commit_parents_kept(asker.repo, head, timeout)
            .await?;
        let [parent] = parents.as_slice() else {
            return None;
        };
        let single = self
            .kept()
            .chains
            .single_commit_range(&key, (head, parent), tip);
        if !single {
            return None;
        }
        carried(asker, mr, (head, tip), "single_commit", 1);
        Some(RangeRead::Commits(vec![head.clone()])) // clone: the range owns its ids
    }

    /// `tip` in the chain of `key` (`Some`), reading the one move from the
    /// chain's last tip when it is new; `None` when it cannot be (git
    /// failed, the chain moved on meanwhile, fewer than two calls left).
    /// A tip that is no forward move of the last (a reset, an older tip,
    /// a move too long) starts the chain again.
    async fn chain_to(
        &self,
        asker: Asker<'_>,
        mr: &StoredMergeRequest,
        key: &ChainKey,
        tip: &ObjectId,
        budget: &mut Budget,
    ) -> Option<()> {
        let last = {
            let kept = self.kept();
            if kept.chains.has(key, tip) {
                return Some(());
            }
            kept.chains.last(key)
        };
        let Some(last) = last else {
            // clone: the chain owns its ids
            self.kept().chains.start(key.clone(), tip.clone());
            return self.kept().chains.has(key, tip).then_some(());
        };
        // The range itself still has a call if this one is spent.
        if budget.calls_left() < 2 {
            return None;
        }
        // Review MEDIUM: a third of what is left at most, so the range
        // read after a carry that fails keeps its time.
        let timeout = budget.next().ok()?.min(budget.left() / 3);
        let read = self
            .git
            .moved_since(&self.storage, asker.repo, (&last, tip), MOVED_MAX, timeout)
            .await;
        match read {
            Ok(Some(added)) => {
                let set = added.into_iter().collect();
                // clone: the chain owns its ids
                let mut kept = self.kept();
                // Review MEDIUM: another evaluation may have appended the
                // same tip meanwhile (the same answer).
                let appended = kept.chains.append(key, &last, tip.clone(), set);
                (appended || kept.chains.has(key, tip)).then_some(())
            }
            Ok(None) => {
                // Review MEDIUM: an older tip read late is not a reset; the
                // chain starts again only when the same tip is refused
                // twice in a row (a reset, or a move too long to keep).
                let mut kept = self.kept();
                if kept.chains.refused_again(key, tip) {
                    kept.chains.restart(key.clone(), tip.clone()); // clone: as above
                    return Some(());
                }
                None
            }
            Err(e) => {
                tracing::debug!(
                    target: "forge_review",
                    event = "forge.review.range_move_unread",
                    request_id = %asker.request_id,
                    merge_request_id = mr.id.get(),
                    error_code = e.code().id(),
                    "the target's move could not be read; the range is read from git"
                );
                None
            }
        }
    }

    /// The range's commits (newest first), or why they are unknown.
    async fn range(
        &self,
        asker: Asker<'_>,
        mr: &StoredMergeRequest,
        head: &ObjectId,
        tip: &ObjectId,
        budget: &mut Budget,
    ) -> RangeRead {
        let Ok(timeout) = budget.next() else {
            spent(asker, mr, "range_commits", "budget");
            return RangeRead::Unknown("timeout");
        };
        match self
            .git
            .range_commits(
                &self.storage,
                asker.repo,
                Some(tip),
                head,
                committers::MAX_RANGE_COMMITS,
                timeout,
            )
            .await
        {
            Ok(Some(range)) => RangeRead::Commits(range.commits),
            Ok(None) => RangeRead::Unknown("range_too_long"),
            Err(e) => {
                warn_unread(asker, mr, "range_commits", &e);
                RangeRead::Unknown(git_reason(&e))
            }
        }
    }

    /// The target tip's CODEOWNERS file as git answers it (read and
    /// parsed; out of budget: unread).
    async fn codeowners_read(
        &self,
        asker: Asker<'_>,
        tip: &ObjectId,
        budget: &mut Budget,
    ) -> CodeownersRead {
        let Ok(timeout) = budget.next() else {
            // Out of budget: unread (the one warn of `codeowners_from`).
            return CodeownersRead::Unread {
                path: "",
                parsed: Err(CodeownersError::file("read_failed")),
                git_error: None,
                transient: true,
            };
        };
        let (path, parsed, git_error) = match self
            .git
            .codeowners_file(
                &self.storage,
                asker.repo,
                tip,
                codeowners::MAX_BYTES,
                timeout,
            )
            .await
        {
            Ok(CodeownersFile::Absent) => return CodeownersRead::Absent,
            Ok(CodeownersFile::Found { path, bytes }) => (path, codeowners::parse(&bytes), None),
            Ok(CodeownersFile::TooLarge { path }) => {
                (path, Err(CodeownersError::file("too_large")), None)
            }
            Ok(CodeownersFile::NotAFile { path }) => {
                (path, Err(CodeownersError::file("not_a_file")), None)
            }
            Err(e) => ("", Err(CodeownersError::file("read_failed")), Some(e)),
        };
        let transient = git_error.is_some();
        CodeownersRead::Unread {
            path,
            parsed,
            git_error,
            transient,
        }
    }
}

impl ReviewGit {
    /// The kept answers (a poisoned lock is taken over: an entry is
    /// inserted whole or not at all).
    fn kept(&self) -> std::sync::MutexGuard<'_, KeptReads> {
        self.kept
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// How many (head, tip) answers [`KeptReads`] holds (ADR-0037 Amendment
/// 2026-11-30 i); past it the oldest goes first.
const KEPT_PAIRS: usize = 512;
/// How many tips' CODEOWNERS answers it holds (each at most
/// `codeowners::MAX_BYTES` of file: about 1 MiB in all).
const KEPT_TIPS: usize = 16;
/// The most paths or range commits of one kept answer, and the most bytes
/// of its paths: a longer answer is read again each time (a bound on the
/// memory only: 512 answers stay within about 6 MiB).
const KEPT_ITEMS_MAX: usize = 64;
const KEPT_PATH_BYTES_MAX: usize = 8 * 1024;

/// (repository, head, target tip).
type PairKey = (RepoId, ObjectId, ObjectId);
/// (repository, head).
type HeadKey = (RepoId, ObjectId);

/// The most commits one target move adds that the chain of tips keeps
/// (ADR-0037 Amendment 2026-11-30 k; a longer move starts the chain
/// again). At most 16 chains of 64 moves: about 20 MiB in the worst case,
/// a few KiB for the merge train's moves.
const MOVED_MAX: usize = 256;
/// (repository, target tip).
type TipKey = (RepoId, ObjectId);

/// ADR-0037 Amendment 2026-11-30 i: git's settled answers of
/// [`ReviewGit::reads`], keyed by the object ids they are about — the
/// changed paths and the range of (head, tip), the CODEOWNERS file of the
/// tip. A commit id names its tree and its parents, so the same ids always
/// get the same answer from git: a kept answer is never stale. Only git's
/// own answers are kept — never a timeout, a spent budget or a failed git
/// (the rule of `GitReads::settled`), nor `path_too_long` (its warn is each
/// evaluation's), nor an answer longer than [`KEPT_ITEMS_MAX`] or
/// [`KEPT_PATH_BYTES_MAX`].
///
/// Known limits (review LOW): two evaluations that miss at the same time
/// both read git (the second insert is a no-op); and an answer outlives
/// its objects — after a prune or a restore that loses them a kept answer
/// still says what git said, where a new read would fail closed (the merge
/// itself still needs the objects, so nothing lands on it).
#[derive(Default)]
pub(crate) struct KeptReads {
    pairs: HashMap<PairKey, (ChangedPathsFact, RangeRead)>,
    pair_order: VecDeque<PairKey>,
    tips: HashMap<TipKey, CodeownersRead>,
    tip_order: VecDeque<TipKey>,
    /// Amendment k: each head's latest kept range and its tip.
    heads: HashMap<HeadKey, (ObjectId, Vec<ObjectId>)>,
    head_order: VecDeque<HeadKey>,
    /// Amendment k: the target branches' chains of tips.
    chains: TipChains,
}

impl KeptReads {
    fn pair(&self, key: &PairKey) -> Option<(ChangedPathsFact, RangeRead)> {
        self.pairs.get(key).cloned() // clone: the evaluation owns its facts
    }

    fn latest_range(&self, key: &HeadKey) -> Option<(ObjectId, Vec<ObjectId>)> {
        self.heads.get(key).cloned() // clone: the evaluation owns its ids
    }

    fn codeowners(&self, key: &TipKey) -> Option<CodeownersRead> {
        self.tips.get(key).map(CodeownersRead::share)
    }

    fn keep_pair(&mut self, key: PairKey, changed: &ChangedPathsFact, range: &RangeRead) {
        let changed_kept = match changed {
            ChangedPathsFact::Known(paths) => {
                paths.len() <= KEPT_ITEMS_MAX
                    && paths.iter().map(String::len).sum::<usize>() <= KEPT_PATH_BYTES_MAX
            }
            ChangedPathsFact::Conflict => true,
            ChangedPathsFact::Unknown(reason) => {
                matches!(*reason, "too_many_paths" | "non_utf8_path")
            }
        };
        let range_kept = match range {
            RangeRead::Commits(commits) => commits.len() <= KEPT_ITEMS_MAX,
            RangeRead::Unknown(reason) => *reason == "range_too_long",
        };
        if changed_kept && range_kept {
            if let RangeRead::Commits(commits) = range {
                let (repo, head, tip) = &key;
                // clone: the head's latest range is an entry of its own
                let head_key: HeadKey = (*repo, head.clone());
                let latest = (tip.clone(), commits.clone());
                match self.heads.get_mut(&head_key) {
                    Some(entry) => *entry = latest,
                    None => bounded_insert(
                        (&mut self.heads, &mut self.head_order),
                        KEPT_PAIRS,
                        head_key,
                        latest,
                    ),
                }
            }
            bounded_insert(
                (&mut self.pairs, &mut self.pair_order),
                KEPT_PAIRS,
                key,
                (changed.clone(), range.clone()), // clone: the evaluation keeps its own
            );
        }
    }

    fn keep_codeowners(&mut self, key: TipKey, read: &CodeownersRead) {
        if read.settled() {
            bounded_insert(
                (&mut self.tips, &mut self.tip_order),
                KEPT_TIPS,
                key,
                read.share(),
            );
        }
    }
}

/// Insert `value` at `key` unless it is there; past `cap` entries the
/// oldest goes first.
fn bounded_insert<K: Clone + Eq + Hash, V>(
    (map, order): (&mut HashMap<K, V>, &mut VecDeque<K>),
    cap: usize,
    key: K,
    value: V,
) {
    if map.contains_key(&key) {
        return;
    }
    while order.len() >= cap {
        let Some(old) = order.pop_front() else {
            break;
        };
        map.remove(&old);
    }
    order.push_back(key.clone()); // clone: the map keeps the other
    map.insert(key, value);
}

/// Plan 18 S10 leftover (ADR-0037 Amendment 2026-11-29 e): the git reads
/// of many merge requests on one target tip — a merge-queue build's
/// members on its base — with one git process per kind instead of one per
/// member: the stored merge results' paths and the trial merges' paths in
/// one `diff-tree --stdin`, the trial merges in one `merge-tree --stdin`,
/// the ranges from the build's one walk of the train (`graph`, walked from
/// `tip`), CODEOWNERS once. Each answer is the one [`ReviewGit::reads`]
/// gives the same member: whatever a batch cannot answer (a git without
/// `--stdin`, a failed batch, a range outside the walk, a CODEOWNERS read
/// that failed) is read for that member as [`ReviewGit::reads`] reads it,
/// with its own [`Budget`] until `deadline`.
impl ReviewGit {
    pub(crate) async fn reads_many(
        &self,
        db: &Db,
        asker: Asker<'_>,
        members: &[(&StoredMergeRequest, &ObjectId)],
        tip: &ObjectId,
        graph: Option<&forge_git::batched::CommitGraph>,
        deadline: Instant,
    ) -> Vec<Result<GitReads, ForgeError>> {
        let timeout = deadline
            .saturating_duration_since(Instant::now())
            .min(super::READ_TIMEOUT);
        let graph = graph.filter(|g| g.base() == tip);
        let mut out: Vec<Option<Result<GitReads, ForgeError>>> = Vec::new();
        let mut stored: Vec<Option<ObjectId>> = Vec::with_capacity(members.len());
        for (mr, head) in members {
            match review::merge_result_of_read(db, mr.id, head, tip).await {
                Ok(s) => {
                    stored.push(s);
                    out.push(None);
                }
                Err(e) => {
                    stored.push(None);
                    out.push(Some(Err(e)));
                }
            }
        }
        if timeout.is_zero() {
            return self
                .reads_alone(db, asker, members, tip, out, deadline)
                .await;
        }
        // The trial merges of the members without a stored result.
        let trial: Vec<usize> = (0..members.len())
            .filter(|&i| out[i].is_none() && stored[i].is_none())
            .collect();
        let pairs: Vec<(ObjectId, ObjectId)> = trial
            .iter()
            .map(|&i| (tip.clone(), members[i].1.clone())) // clone: the batch owns its pairs
            .collect();
        let limits = MergeTreeLimits {
            timeout,
            ..MergeTreeLimits::default()
        };
        let merged = match self
            .git
            .merge_trees_batch(&self.storage, asker.repo, &pairs, limits)
            .await
        {
            Ok(merged) => merged,
            Err(e) => {
                batch_unread(asker, "merge_trees", &e);
                None
            }
        };
        let Some(merged) = merged else {
            return self
                .reads_alone(db, asker, members, tip, out, deadline)
                .await;
        };
        let mut changed: Vec<Option<ChangedPathsFact>> = vec![None; members.len()];
        let mut trees: Vec<(usize, ObjectId)> = Vec::new();
        for (&i, result) in trial.iter().zip(merged) {
            match result {
                MergeTree::Clean { tree } => trees.push((i, tree)),
                MergeTree::Conflicted { .. } => changed[i] = Some(ChangedPathsFact::Conflict),
            }
        }
        let mut asked: Vec<(usize, PathPair)> = Vec::new();
        for (i, result) in stored.iter().enumerate() {
            if let (None, Some(result)) = (&out[i], result) {
                asked.push((
                    i,
                    PathPair::Commits {
                        old: tip.clone(),    // clone: the pair owns its ids
                        new: result.clone(), // clone: as above
                    },
                ));
            }
        }
        if !trees.is_empty() {
            let tip_tree = match self
                .git
                .trees_of(
                    &self.storage,
                    asker.repo,
                    std::slice::from_ref(tip),
                    timeout,
                )
                .await
            {
                Ok(mut t) => t.pop(),
                Err(e) => {
                    batch_unread(asker, "trees_of", &e);
                    return self
                        .reads_alone(db, asker, members, tip, out, deadline)
                        .await;
                }
            };
            let Some(tip_tree) = tip_tree else {
                return self
                    .reads_alone(db, asker, members, tip, out, deadline)
                    .await;
            };
            for (i, tree) in trees {
                asked.push((
                    i,
                    PathPair::Trees {
                        old: tip_tree.clone(), // clone: as above
                        new: tree,
                    },
                ));
            }
        }
        let pairs: Vec<PathPair> = asked.iter().map(|(_, p)| p.clone()).collect(); // clone: the call's input
        match self
            .git
            .changed_paths_batch(
                &self.storage,
                asker.repo,
                &pairs,
                MAX_CHANGED_PATHS,
                timeout,
            )
            .await
        {
            Ok(paths) => {
                for ((i, _), paths) in asked.iter().zip(paths) {
                    if let Some((mr, _)) = members.get(*i) {
                        changed[*i] = Some(paths_fact(asker, mr, paths));
                    }
                }
            }
            Err(e) => {
                batch_unread(asker, "changed_paths", &e);
                return self
                    .reads_alone(db, asker, members, tip, out, deadline)
                    .await;
            }
        }
        let codeowners = self
            .codeowners_read(asker, tip, &mut Budget::until(deadline, 1))
            .await;
        let shared = codeowners.settled();
        for (i, (mr, head)) in members.iter().enumerate() {
            if out[i].is_some() {
                continue;
            }
            let mut budget = Budget::until(deadline, super::JOB_CALLS);
            let Some(changed) = changed[i].take() else {
                out[i] = Some(Box::pin(self.reads(db, asker, mr, head, tip, &mut budget)).await);
                continue;
            };
            let walked = graph.and_then(|g| g.range(head, tip, committers::MAX_RANGE_COMMITS));
            let range = match walked {
                Some(Some(range)) => RangeRead::Commits(range.commits),
                Some(None) => RangeRead::Unknown("range_too_long"),
                None => self.range(asker, mr, head, tip, &mut budget).await,
            };
            let codeowners = if shared {
                codeowners.share()
            } else {
                self.codeowners_read(asker, tip, &mut budget).await
            };
            out[i] = Some(Ok(GitReads {
                head: (*head).clone(), // clone: the reads name their shas
                tip: tip.clone(),      // clone: as above
                changed,
                range,
                codeowners,
            }));
        }
        settle_all(out)
    }

    /// [`ReviewGit::reads`] for every member not answered yet.
    async fn reads_alone(
        &self,
        db: &Db,
        asker: Asker<'_>,
        members: &[(&StoredMergeRequest, &ObjectId)],
        tip: &ObjectId,
        mut out: Vec<Option<Result<GitReads, ForgeError>>>,
        deadline: Instant,
    ) -> Vec<Result<GitReads, ForgeError>> {
        for (i, (mr, head)) in members.iter().enumerate() {
            if out[i].is_none() {
                let mut budget = Budget::until(deadline, super::JOB_CALLS);
                out[i] = Some(Box::pin(self.reads(db, asker, mr, head, tip, &mut budget)).await);
            }
        }
        settle_all(out)
    }
}

/// Every member's answer (each slot is filled before this is called; an
/// empty one would be a bug, answered as an internal error, never as a
/// fact).
fn settle_all(out: Vec<Option<Result<GitReads, ForgeError>>>) -> Vec<Result<GitReads, ForgeError>> {
    out.into_iter()
        .map(|r| {
            r.unwrap_or_else(|| {
                Err(ForgeError::new(ErrorCode::Internal)
                    .with_context("reason", "approval_batch_slot_empty"))
            })
        })
        .collect()
}

/// A batched read that did not answer (each member is read alone).
fn batch_unread(asker: Asker<'_>, what: &'static str, e: &ForgeError) {
    tracing::info!(
        target: "forge_review",
        event = "forge.review.approval_batch_unread",
        error_code = e.code().id(),
        request_id = %asker.request_id,
        project_id = asker.project.get(),
        what,
        error = %e,
        "a batched approval read did not answer; each merge request is read alone"
    );
}

impl CodeownersRead {
    /// git's own answer (absent, or read and parsed or not): the same for
    /// every member on the tip. Out of budget or a git failure is not.
    fn settled(&self) -> bool {
        match self {
            Self::Absent => true,
            Self::Unread {
                git_error,
                transient,
                ..
            } => git_error.is_none() && !transient,
        }
    }

    /// The same answer for another member ([`Self::settled`] reads only).
    fn share(&self) -> Self {
        match self {
            Self::Absent => Self::Absent,
            Self::Unread {
                path,
                parsed,
                transient,
                ..
            } => Self::Unread {
                path,
                parsed: parsed.clone(), // clone: each member owns its file
                git_error: None,
                transient: *transient,
            },
        }
    }
}

/// The git reads of one approval evaluation (plan 18 S10,
/// [`ReviewGit::reads`]): what git answered for (`head`, `tip`).
#[derive(Debug)]
pub(crate) struct GitReads {
    pub(crate) head: ObjectId,
    pub(crate) tip: ObjectId,
    changed: ChangedPathsFact,
    range: RangeRead,
    codeowners: CodeownersRead,
}

impl GitReads {
    /// Whether every answer is git's own about these objects: none is a
    /// timeout, a spent budget or a failed git (those may answer otherwise
    /// when asked again, so such reads are never kept for later).
    pub(crate) fn settled(&self) -> bool {
        let transient = |reason: &str| matches!(reason, "timeout" | "git_failed");
        let changed = !matches!(&self.changed, ChangedPathsFact::Unknown(r) if transient(r));
        let range = !matches!(&self.range, RangeRead::Unknown(r) if transient(r));
        let codeowners = !matches!(
            &self.codeowners,
            CodeownersRead::Unread {
                transient: true,
                ..
            }
        );
        changed && range && codeowners
    }
}

/// The range's commits as git answered.
#[derive(Debug, Clone)]
enum RangeRead {
    Commits(Vec<ObjectId>),
    Unknown(&'static str),
}

/// The CODEOWNERS file as git answered.
#[derive(Debug)]
enum CodeownersRead {
    Absent,
    /// Read (or not: `parsed` says why), not yet resolved.
    Unread {
        path: &'static str,
        parsed: Result<Codeowners, CodeownersError>,
        git_error: Option<ForgeError>,
        /// Out of budget or a git failure.
        transient: bool,
    },
}

/// Plan 18 S10: the database half of [`ReviewGit::facts`] on `reads` (the
/// pushers of the range, the CODEOWNERS owners and their match, the
/// selectors' units) - no git process.
pub(crate) async fn facts_from(
    db: &Db,
    asker: Asker<'_>,
    mr: &StoredMergeRequest,
    reads: GitReads,
    budget: &Budget,
) -> Result<GitFacts, ForgeError> {
    let GitReads {
        tip,
        changed,
        range,
        codeowners,
        ..
    } = reads;
    let committers = committers_from(db, asker, mr, range, budget).await?;
    let codeowners = codeowners_from(db, asker, mr, (&tip, &changed), codeowners, budget).await?;
    let targets = selector_targets(db, mr).await?;
    Ok(GitFacts {
        committers,
        changed,
        codeowners,
        targets,
    })
}

/// The committers of the range: its commits' pushers, recorded at receive
/// time (M3 R5 round 4), bounded by the budget's time.
async fn committers_from(
    db: &Db,
    asker: Asker<'_>,
    mr: &StoredMergeRequest,
    range: RangeRead,
    budget: &Budget,
) -> Result<Committers, ForgeError> {
    let commits = match range {
        RangeRead::Commits(commits) => commits,
        RangeRead::Unknown(reason) => return Ok(Committers::Unknown(reason)),
    };
    let read = review::range_pushers(db, asker.project, asker.repo, &commits);
    let pushers = match tokio::time::timeout(budget.left(), read).await {
        Ok(pushers) => pushers?,
        Err(_) => {
            spent(asker, mr, "range_pushers", "deadline");
            return Ok(Committers::Unknown("timeout"));
        }
    };
    Ok(committers::committers_of(&commits, &pushers))
}

/// The target tip's CODEOWNERS, resolved and matched against the changed
/// paths (in a blocking task within [`MATCH_BUDGET`]). One warn
/// `forge.review.codeowners_invalid` (FG-REVIEW-0014) when it cannot be
/// used, also for a git failure (its code rides along).
async fn codeowners_from(
    db: &Db,
    asker: Asker<'_>,
    mr: &StoredMergeRequest,
    (tip, changed): (&ObjectId, &ChangedPathsFact),
    read: CodeownersRead,
    budget: &Budget,
) -> Result<CodeownersFact, ForgeError> {
    let (path, parsed, git_error) = match read {
        CodeownersRead::Absent => return Ok(CodeownersFact::Absent),
        CodeownersRead::Unread {
            path,
            parsed,
            git_error,
            ..
        } => (path, parsed, git_error),
    };
    let mut join_error: Option<String> = None;
    let resolved = match parsed {
        Ok(file) => resolve(db, file).await?,
        Err(e) => Err(e),
    };
    let fact = match resolved {
        Ok((file, owners)) => {
            let paths = match changed {
                ChangedPathsFact::Known(paths) => paths.clone(), // clone: moved to the blocking task
                ChangedPathsFact::Conflict | ChangedPathsFact::Unknown(_) => Vec::new(),
            };
            match matched(file.clone(), paths, budget.deadline()).await {
                // clone: the task owns its copy
                Ok(matched) => CodeownersFact::Valid {
                    path,
                    file,
                    owners,
                    matched,
                },
                Err((reason, join)) => {
                    join_error = join;
                    CodeownersFact::Invalid(CodeownersError::file(reason))
                }
            }
        }
        Err(e) => CodeownersFact::Invalid(e),
    };
    if let CodeownersFact::Invalid(e) = &fact {
        tracing::warn!(
            target: "forge_review",
            event = "forge.review.codeowners_invalid",
            error_code = ErrorCode::CodeownersInvalid.id(),
            git_error_code = git_error.as_ref().map(|g| g.code().id()),
            git_error = git_error.as_ref().map(|g| g.to_string()),
            join_error = join_error.as_deref(),
            request_id = %asker.request_id,
            merge_request_id = mr.id.get(),
            project_id = asker.project.get(),
            target_sha = tip.as_str(),
            path,
            line = e.line,
            reason = e.reason,
            "the target branch's CODEOWNERS cannot be used; the merge is blocked"
        );
    }
    Ok(fact)
}

/// The units the project's approval rules' selectors name for `mr`'s
/// author now (ADR-0038 §3.1): nothing is read when no rule has a
/// selector. Candidates are people with Developer and above, never the
/// author (`escalate: parent` when none is in the base unit).
pub(crate) async fn selector_targets(
    db: &Db,
    mr: &StoredMergeRequest,
) -> Result<SelectorTargets, ForgeError> {
    let rules = review::approval_rules(db, mr.project_id).await?;
    let mut selectors: Vec<forge_core::approver::ApproverSelector> = Vec::new();
    for s in rules.iter().flat_map(|r| r.selectors.iter()) {
        if !selectors.contains(s) {
            selectors.push(s.clone()); // clone: the resolution owns its selectors
        }
    }
    if selectors.is_empty() {
        return Ok(SelectorTargets::default());
    }
    let resolution = forge_db::org_master::resolve_selectors(
        db,
        mr.project_id,
        Some(mr.author),
        &selectors,
        forge_core::Role::Developer,
        &[mr.author],
    )
    .await?;
    Ok(SelectorTargets(
        resolution
            .selectors
            .into_iter()
            .map(|r| (r.selector, r.target))
            .collect(),
    ))
}

/// The CODEOWNERS lines the changed paths need (line → paths), computed in
/// a blocking task until the earlier of [`MATCH_BUDGET`] and `deadline`
/// (checked inside the matching, and the await itself bounded). Past it:
/// `match_budget`; the task panicked: `match_failed` with the join message
/// (R5 re-review round 2) — both fail closed.
async fn matched(
    file: Codeowners,
    paths: Vec<String>,
    deadline: Instant,
) -> Result<BTreeMap<u32, usize>, (&'static str, Option<String>)> {
    let deadline = deadline.min(Instant::now() + MATCH_BUDGET);
    let task =
        tokio::task::spawn_blocking(move || codeowners::owned_lines(&file, &paths, Some(deadline)));
    // A little past the deadline: the task checks it itself and returns.
    let bound = deadline.saturating_duration_since(Instant::now()) + Duration::from_millis(500);
    match tokio::time::timeout(bound, task).await {
        Ok(Ok(Some(lines))) => Ok(lines),
        Ok(Ok(None)) | Err(_) => Err(("match_budget", None)),
        Ok(Err(join)) => Err(("match_failed", Some(join.to_string()))),
    }
}

/// Resolve every owner of `file`: a single name is an active user, else a
/// top-level group of that path; `@a/b` a group by its full path. An
/// owner that does not resolve (missing, disabled, or not visible) is
/// `unknown_owner` on the first line naming it — the same answer for every
/// kind of absence (R5 review: no existence oracle).
async fn resolve(
    db: &Db,
    file: Codeowners,
) -> Result<Result<(Codeowners, BTreeMap<Owner, OwnerRef>), CodeownersError>, ForgeError> {
    let owners = file.owners();
    let names: Vec<String> = owners
        .iter()
        .filter_map(|o| match o {
            Owner::Name(n) => Some(n.clone()), // clone: the query binds owned names
            Owner::Group(_) => None,
        })
        .collect();
    let paths: Vec<String> = owners
        .iter()
        .map(|o| match o {
            Owner::Name(n) | Owner::Group(n) => n.clone(), // clone: as above
        })
        .collect();
    let found = review::owners(db, &names, &paths).await?;
    let users: BTreeMap<&str, forge_core::UserId> = found
        .users
        .iter()
        .map(|(n, id)| (n.as_str(), *id))
        .collect();
    let groups: BTreeMap<&str, forge_core::GroupId> = found
        .groups
        .iter()
        .map(|(p, id)| (p.as_str(), *id))
        .collect();
    let mut resolved = BTreeMap::new();
    for owner in owners {
        let r = match &owner {
            Owner::Name(n) => users
                .get(n.as_str())
                .map(|u| OwnerRef::User(*u))
                .or_else(|| groups.get(n.as_str()).map(|g| OwnerRef::Group(*g))),
            Owner::Group(p) => groups.get(p.as_str()).map(|g| OwnerRef::Group(*g)),
        };
        match r {
            Some(r) => {
                resolved.insert(owner, r);
            }
            None => {
                let line = file
                    .rules
                    .iter()
                    .find(|rule| rule.owners.contains(&owner))
                    .map_or(0, |rule| rule.line);
                return Ok(Err(CodeownersError {
                    line,
                    reason: "unknown_owner",
                }));
            }
        }
    }
    Ok(Ok((file, resolved)))
}

#[cfg(test)]
mod kept_tests {
    use super::*;

    fn id(n: u8) -> ObjectId {
        ObjectId::parse(&format!("{n:02x}").repeat(20)).expect("oid")
    }

    fn pair(n: u8) -> PairKey {
        (RepoId::new(1), id(n), id(200))
    }

    fn commits() -> RangeRead {
        RangeRead::Commits(vec![id(7)])
    }

    /// ADR-0037 Amendment 2026-11-30 i: git's own answers are kept and
    /// given back as they were; a timeout, a spent budget, a failed git or
    /// `path_too_long` never is (asked again, git may answer otherwise).
    #[test]
    fn only_settled_answers_are_kept() {
        let mut kept = KeptReads::default();
        let known = ChangedPathsFact::Known(vec!["docs/a.md".to_owned()]);
        kept.keep_pair(pair(1), &known, &commits());
        let (changed, range) = kept.pair(&pair(1)).expect("kept");
        assert_eq!(changed, known);
        assert!(matches!(range, RangeRead::Commits(c) if c == vec![id(7)]));
        kept.keep_pair(pair(2), &ChangedPathsFact::Conflict, &commits());
        kept.keep_pair(
            pair(3),
            &ChangedPathsFact::Unknown("too_many_paths"),
            &RangeRead::Unknown("range_too_long"),
        );
        assert!(kept.pair(&pair(2)).is_some(), "a conflict is git's answer");
        assert!(kept.pair(&pair(3)).is_some(), "so are the bounds");
        for (n, reason) in [(4, "timeout"), (5, "git_failed"), (6, "path_too_long")] {
            kept.keep_pair(pair(n), &ChangedPathsFact::Unknown(reason), &commits());
            assert!(kept.pair(&pair(n)).is_none(), "{reason} is not kept");
        }
        kept.keep_pair(pair(8), &known, &RangeRead::Unknown("timeout"));
        assert!(kept.pair(&pair(8)).is_none(), "a range timeout is not kept");
        let long = ChangedPathsFact::Known(vec!["a".to_owned(); KEPT_ITEMS_MAX + 1]);
        kept.keep_pair(pair(9), &long, &commits());
        assert!(kept.pair(&pair(9)).is_none(), "a long answer is read again");
        let wide = ChangedPathsFact::Known(vec!["a".repeat(KEPT_PATH_BYTES_MAX + 1)]);
        kept.keep_pair(pair(10), &wide, &commits());
        assert!(kept.pair(&pair(10)).is_none(), "so is a wide one");
        let tip: TipKey = (RepoId::new(1), id(200));
        kept.keep_codeowners(
            tip.clone(), // clone: asked below
            &CodeownersRead::Unread {
                path: "CODEOWNERS",
                parsed: Err(CodeownersError::file("read_failed")),
                git_error: Some(ForgeError::new(ErrorCode::GitTimeout)),
                transient: true,
            },
        );
        assert!(kept.codeowners(&tip).is_none(), "a failed read is not kept");
        kept.keep_codeowners(tip.clone(), &CodeownersRead::Absent); // clone: asked below
        assert!(matches!(
            kept.codeowners(&tip),
            Some(CodeownersRead::Absent)
        ));
        let other_repo: TipKey = (RepoId::new(2), id(200));
        assert!(
            kept.codeowners(&other_repo).is_none(),
            "keyed by repository"
        );
    }

    /// The oldest answer goes first past the bound; the newest stay.
    #[test]
    fn the_kept_answers_are_bounded_oldest_first() {
        let mut kept = KeptReads::default();
        let known = ChangedPathsFact::Known(Vec::new());
        for n in 0..=u8::try_from(KEPT_PAIRS / 4).expect("small") {
            for repo in 1..=4 {
                kept.keep_pair((RepoId::new(repo), id(n), id(200)), &known, &commits());
            }
        }
        assert_eq!(kept.pairs.len(), KEPT_PAIRS);
        assert_eq!(kept.pair_order.len(), KEPT_PAIRS);
        assert!(kept.pair(&pair(0)).is_none(), "the oldest went first");
        let last = u8::try_from(KEPT_PAIRS / 4).expect("small");
        assert!(kept.pair(&pair(last)).is_some(), "the newest stays");
    }

    /// ADR-0037 Amendment 2026-11-30 k: a head's latest kept range is the
    /// one of its newest tip (and only a range git answered with commits).
    #[test]
    fn a_heads_latest_range_is_kept() {
        let mut kept = KeptReads::default();
        let known = ChangedPathsFact::Known(Vec::new());
        let head: HeadKey = (RepoId::new(1), id(1));
        kept.keep_pair((RepoId::new(1), id(1), id(200)), &known, &commits());
        kept.keep_pair(
            (RepoId::new(1), id(1), id(201)),
            &known,
            &RangeRead::Commits(vec![id(8)]),
        );
        kept.keep_pair(
            (RepoId::new(1), id(1), id(202)),
            &known,
            &RangeRead::Unknown("range_too_long"),
        );
        let (tip, range) = kept.latest_range(&head).expect("kept");
        assert_eq!((tip, range), (id(201), vec![id(8)]));
        assert_eq!(kept.heads.len(), 1);
        assert!(kept.latest_range(&(RepoId::new(2), id(1))).is_none());
    }
}
