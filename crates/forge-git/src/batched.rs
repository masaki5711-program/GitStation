//! One git process for many answers of one kind (plan 18 S10 leftover,
//! ADR-0037 Amendment 2026-11-29 e). A merge-queue build asks the same
//! question for every member of its train (up to 32 for a document batch)
//! and each git process costs ~20–40 ms on Windows; these ask them all at
//! once and answer exactly what the one-pair calls answer:
//!
//! - [`Git::changed_paths_batch`]: `diff-tree --stdin --always --no-renames
//!   -r -z --raw` — [`Git::changed_paths`] of many pairs. A pair of commits
//!   is the line `<new> <old>` (git diffs the commit against the one parent
//!   it is given; its answer starts with `<new>\0`); a pair of trees is
//!   `<old> <new>` (its answer starts with `<old> <new>\n`). `--always`
//!   prints that header for an empty diff too, and `--raw` makes every
//!   entry two records (`:<modes ids status>`, then the path), so the
//!   answers split at the headers whatever the paths are called.
//! - [`Git::merge_trees_batch`]: `merge-tree --write-tree --stdin
//!   --name-only --no-messages -z` (git 2.40) — [`Git::merge_tree`] of many
//!   pairs; each answer is `<1|0>\0<tree>\0[<conflicted path>\0…]\0`. Input
//!   is written whole before anything is read: git 2.40–2.45 do not flush
//!   between merges. A git without `--stdin` (2.38, 2.39) exits 129; the
//!   handle remembers it and answers `None` without starting git again.
//! - [`Git::trees_of`]: `cat-file --batch-check` of `<commit>^{tree}`.
//! - [`Git::commit_graph`]: `rev-list --parents -n <cap+1> <tips…>
//!   ^<base>` once; [`CommitGraph`] answers [`Git::range_commits`] and the
//!   commit lists of [`Git::new_commits`] for updates inside it, in
//!   process (module docs of [`CommitGraph`]).
//! - [`Git::prime_merge_bases`]: the same walk from many heads; where it
//!   shows a head's merge base with `base` is unique, the answer
//!   [`Git::merge_base`] would give is kept in the handle's memo
//!   (`crate::merge_base_memo`), so the next `merge_base` of that pair
//!   starts no git.
//!
//! Every output is read strictly: anything but exactly the answers asked
//! for (a skipped or echoed input line, a missing object, an output past
//! its cap, a non-zero exit) is `FG-GIT-0003 reason=unexpected_output` or
//! git's own failure for the whole call, and the callers then ask the
//! one-pair calls, whose answers these equal. Object ids reach git only as
//! validated ids — on stdin, or as revisions after `--end-of-options`.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::time::Duration;

use forge_core::push::MAX_LISTED_COMMITS;
use forge_core::{ObjectId, RepoId};
use forge_errors::{ErrorCode, ForgeError};

use crate::command::Git;
use crate::mergeability::{MergeTree, MergeTreeLimits};
use crate::review_inputs::{ChangedPaths, CommitRange};
use crate::revision::Revision;
use crate::storage::StorageRoot;
use crate::CommitList;

/// One pair of [`Git::changed_paths_batch`]: what [`Git::changed_paths`]
/// would be asked with `old` as its base and `new` as its head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathPair {
    /// Two commits.
    Commits { old: ObjectId, new: ObjectId },
    /// Two trees.
    Trees { old: ObjectId, new: ObjectId },
}

impl PathPair {
    /// The input line and the header its answer starts with.
    fn line_and_header(&self) -> (String, Vec<u8>) {
        match self {
            Self::Commits { old, new } => (
                format!("{} {}\n", new.as_str(), old.as_str()),
                format!("{}\0", new.as_str()).into_bytes(),
            ),
            Self::Trees { old, new } => {
                let line = format!("{} {}\n", old.as_str(), new.as_str());
                let header = line.clone().into_bytes(); // clone: the same bytes come back
                (line, header)
            }
        }
    }
}

fn unexpected(subcommand: &'static str, reason: &'static str) -> ForgeError {
    ForgeError::new(ErrorCode::GitProcessFailed)
        .with_context("subcommand", subcommand)
        .with_context("reason", reason)
}

/// The bytes [`Git::changed_paths`] reads at most for `max_paths` (its
/// `--name-only` listing: 4 KiB per path and its NUL).
fn name_only_cap(max_paths: usize) -> usize {
    max_paths.saturating_mul(4097).max(4096)
}

/// The record that starts at `at` (up to its NUL) and where the next one
/// starts; `None` without a NUL.
fn record_at(out: &[u8], at: usize) -> Option<(&[u8], usize)> {
    let rest = out.get(at..)?;
    let end = rest.iter().position(|b| *b == 0)?;
    Some((rest.get(..end)?, at + end + 1))
}

/// One pair's answer of [`Git::changed_paths_batch`] as
/// [`Git::changed_paths`] decides it: past its byte cap `TooMany`; else
/// the first of "more than `max_paths`" (`TooMany`) or "not UTF-8"
/// (`NonUtf8`) in git's order, or every path.
fn decide_paths(paths: &[&[u8]], max_paths: usize) -> ChangedPaths {
    let listed: usize = paths.iter().map(|p| p.len() + 1).sum();
    if listed > name_only_cap(max_paths) {
        return ChangedPaths::TooMany;
    }
    let mut out = Vec::with_capacity(paths.len().min(max_paths));
    for path in paths {
        if out.len() >= max_paths {
            return ChangedPaths::TooMany;
        }
        match std::str::from_utf8(path) {
            Ok(p) => out.push(p.to_owned()),
            Err(_) => return ChangedPaths::NonUtf8,
        }
    }
    ChangedPaths::Complete(out)
}

impl Git {
    /// [`Git::changed_paths`] of every pair in one `diff-tree --stdin`, in
    /// order (module docs). `Err`: the whole call (git failed, timed out,
    /// or answered other than asked; the caller asks pair by pair).
    pub async fn changed_paths_batch(
        &self,
        storage: &StorageRoot,
        id: RepoId,
        pairs: &[PathPair],
        max_paths: usize,
        timeout: Duration,
    ) -> Result<Vec<ChangedPaths>, ForgeError> {
        if pairs.is_empty() {
            return Ok(Vec::new());
        }
        let repo = storage.existing(id)?;
        let mut input = String::new();
        let mut headers = Vec::with_capacity(pairs.len());
        for pair in pairs {
            let (line, header) = pair.line_and_header();
            input.push_str(&line);
            headers.push(header);
        }
        // Each pair's own cap, its raw fields and its header.
        let per_pair = name_only_cap(max_paths)
            .saturating_add(max_paths.saturating_mul(160))
            .saturating_add(256);
        let (output, truncated) = self
            .command("diff-tree")
            .arg("--stdin")
            .arg("--always")
            .arg("--no-renames")
            .arg("-r")
            .arg("-z")
            .arg("--raw")
            .repo(&repo)
            .stdin(input.into_bytes())
            .timeout(timeout)
            .output_truncated(per_pair.saturating_mul(pairs.len()))
            .await
            .map_err(|e| e.with_context("repo_id", id.get()))?;
        if truncated {
            return Err(unexpected("diff-tree", "batch_output_cut"));
        }
        let out = &output.stdout;
        let mut at = 0;
        let mut answers = Vec::with_capacity(pairs.len());
        for header in &headers {
            if out.get(at..at + header.len()) != Some(header.as_slice()) {
                return Err(unexpected("diff-tree", "unexpected_output"));
            }
            at += header.len();
            let mut paths: Vec<&[u8]> = Vec::new();
            while out.get(at) == Some(&b':') {
                let (_, next) = record_at(out, at)
                    .ok_or_else(|| unexpected("diff-tree", "unexpected_output"))?;
                let (path, next) = record_at(out, next)
                    .ok_or_else(|| unexpected("diff-tree", "raw_entry_without_path"))?;
                paths.push(path);
                at = next;
            }
            answers.push(decide_paths(&paths, max_paths));
        }
        if at != out.len() {
            return Err(unexpected("diff-tree", "unexpected_output"));
        }
        Ok(answers)
    }

    /// [`Git::merge_tree`] of every `(target, head)` pair in one
    /// `merge-tree --stdin`, in order (module docs). `Ok(None)`: this git
    /// has no `--stdin` (before 2.40; remembered on this handle and its
    /// clones). `Err`: the whole call — git failed (a missing object,
    /// unrelated histories), timed out, or its output passed the batch's
    /// cap (`limits.max_output_bytes` per pair) or was not what was asked;
    /// the caller asks pair by pair (where an overflow is a cut conflict).
    pub async fn merge_trees_batch(
        &self,
        storage: &StorageRoot,
        id: RepoId,
        pairs: &[(ObjectId, ObjectId)],
        limits: MergeTreeLimits,
    ) -> Result<Option<Vec<MergeTree>>, ForgeError> {
        if self.merge_tree_stdin_missing.load(Ordering::Relaxed) {
            return Ok(None);
        }
        if pairs.is_empty() {
            return Ok(Some(Vec::new()));
        }
        let repo = storage.existing(id)?;
        let mut input = String::new();
        for (target, head) in pairs {
            input.push_str(&format!("{} {}\n", target.as_str(), head.as_str()));
        }
        let captured = self
            .command("merge-tree")
            .arg("--write-tree")
            .arg("--stdin")
            .arg("--name-only")
            .arg("--no-messages")
            .arg("-z")
            .repo(&repo)
            .stdin(input.into_bytes())
            .timeout(limits.timeout)
            .output_accepting(
                limits.max_output_bytes.saturating_mul(pairs.len()),
                &[0, 129],
            )
            .await
            .map_err(|e| e.with_context("repo_id", id.get()))?;
        match captured.exit_code {
            Some(0) => {}
            Some(129) => {
                // git's usage error: no `--stdin` (git < 2.40).
                self.merge_tree_stdin_missing.store(true, Ordering::Relaxed);
                tracing::info!(
                    target: "forge_git",
                    event = "forge.git.merge_tree_stdin_unsupported",
                    "git has no merge-tree --stdin (before 2.40): trial merges are asked one at a time"
                );
                return Ok(None);
            }
            Some(_) | None => return Err(unexpected("merge-tree", "batch_output_cut")),
        }
        let out = &captured.output.stdout;
        let mut at = 0;
        let mut answers = Vec::with_capacity(pairs.len());
        let bad = || unexpected("merge-tree", "unexpected_output");
        for _ in pairs {
            let (status, next) = record_at(out, at).ok_or_else(bad)?;
            let (tree, next) = record_at(out, next).ok_or_else(bad)?;
            let tree = ObjectId::parse(&String::from_utf8_lossy(tree)).map_err(|_| bad())?;
            at = next;
            let mut files = Vec::new();
            let mut over_max = false;
            loop {
                let (record, next) = record_at(out, at).ok_or_else(bad)?;
                at = next;
                if record.is_empty() {
                    break;
                }
                if files.len() < limits.max_files {
                    files.push(String::from_utf8_lossy(record).into_owned());
                } else {
                    over_max = true;
                }
            }
            answers.push(match status {
                b"1" if files.is_empty() && !over_max => MergeTree::Clean { tree },
                b"0" => MergeTree::Conflicted {
                    files,
                    files_truncated: over_max,
                },
                _ => return Err(bad()),
            });
        }
        if at != out.len() {
            return Err(bad());
        }
        Ok(Some(answers))
    }

    /// The tree of each commit, in order (`cat-file --batch-check` of
    /// `<commit>^{tree}`). `Err`: any of them is missing or no commit.
    pub async fn trees_of(
        &self,
        storage: &StorageRoot,
        id: RepoId,
        commits: &[ObjectId],
        timeout: Duration,
    ) -> Result<Vec<ObjectId>, ForgeError> {
        if commits.is_empty() {
            return Ok(Vec::new());
        }
        let repo = storage.existing(id)?;
        let mut input = String::new();
        for commit in commits {
            input.push_str(&format!("{}^{{tree}}\n", commit.as_str()));
        }
        let output = self
            .command("cat-file")
            .arg("--batch-check=%(objectname) %(objecttype)")
            .repo(&repo)
            .stdin(input.into_bytes())
            .timeout(timeout)
            .output()
            .await
            .map_err(|e| e.with_context("repo_id", id.get()))?;
        let text = output.stdout_str();
        let mut lines = text.lines();
        let mut trees = Vec::with_capacity(commits.len());
        for _ in commits {
            let line = lines
                .next()
                .ok_or_else(|| unexpected("cat-file", "unexpected_output"))?;
            let tree = match line.split_once(' ') {
                Some((oid, "tree")) => ObjectId::parse(oid).ok(),
                _ => None,
            };
            trees.push(tree.ok_or_else(|| unexpected("cat-file", "not_a_commit"))?);
        }
        if lines.next().is_some() {
            return Err(unexpected("cat-file", "unexpected_output"));
        }
        Ok(trees)
    }

    /// S10 leftover: the merge base of `base` with each of `heads` that
    /// this handle does not know yet, from one walk ([`Git::commit_graph`])
    /// where the walk decides it (`CommitGraph::merge_base_of_tip`), kept
    /// in the memo as `merge-base --all` would answer it (one base, or
    /// none). The number kept. A head the walk does not decide, a walk
    /// past `cap` or a failed walk keeps nothing for it: its
    /// [`Git::merge_base`] asks git as before. Fewer than two unknown
    /// heads start no walk (one `merge-base` costs the same).
    pub async fn prime_merge_bases(
        &self,
        storage: &StorageRoot,
        id: RepoId,
        base: &ObjectId,
        heads: &[ObjectId],
        cap: usize,
        timeout: Duration,
    ) -> Result<usize, ForgeError> {
        let repo = storage.existing(id)?;
        let mut unknown: Vec<ObjectId> = Vec::new();
        for head in heads {
            if self.merge_bases_known.get(&repo, base, head).is_none() && !unknown.contains(head) {
                unknown.push(head.clone()); // clone: the walk owns its tips
            }
        }
        if unknown.len() < 2 {
            return Ok(0);
        }
        let Some(graph) = self
            .commit_graph(storage, id, &unknown, base, cap, timeout)
            .await?
        else {
            return Ok(0);
        };
        let mut kept = 0;
        for head in &unknown {
            if let Some(best) = graph.merge_base_of_tip(head) {
                let bases = crate::mergeability::MergeBases {
                    best,
                    several: false,
                };
                self.merge_bases_known.put(&repo, base, head, &bases);
                kept += 1;
            }
        }
        Ok(kept)
    }

    /// The commits reachable from `tips` and not from `base`, with their
    /// parents, from one `rev-list --parents` (`None`: more than `cap`).
    pub async fn commit_graph(
        &self,
        storage: &StorageRoot,
        id: RepoId,
        tips: &[ObjectId],
        base: &ObjectId,
        cap: usize,
        timeout: Duration,
    ) -> Result<Option<CommitGraph>, ForgeError> {
        let repo = storage.existing(id)?;
        let mut command = self
            .command("rev-list")
            .arg("--parents")
            .arg("-n")
            .arg_owned(cap.saturating_add(1).to_string());
        let mut asked = HashSet::new();
        for tip in tips {
            if asked.insert(tip) {
                command = command.revision(Revision::object_id(tip.as_str())?);
            }
        }
        if asked.is_empty() {
            return Ok(Some(CommitGraph::empty(base)));
        }
        let tips: HashSet<ObjectId> = asked.into_iter().cloned().collect(); // clone: the graph names its tips
        let output = command
            .revision(Revision::object_id(base.as_str())?.excluding())
            .repo(&repo)
            .timeout(timeout)
            .output()
            .await
            .map_err(|e| e.with_context("repo_id", id.get()))?;
        let mut graph = CommitGraph::empty(base);
        graph.tips = tips;
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let mut ids = line.split_ascii_whitespace().map(|raw| {
                ObjectId::parse(raw).map_err(|_| unexpected("rev-list", "unexpected_output"))
            });
            let Some(commit) = ids.next() else {
                continue;
            };
            let parents = ids.collect::<Result<Vec<_>, _>>()?;
            let commit = commit?;
            if graph.index.contains_key(&commit) {
                return Err(unexpected("rev-list", "unexpected_output"));
            }
            graph.index.insert(commit.clone(), graph.order.len()); // clone: the index and the order
            graph.order.push(commit);
            graph.parents.push(parents);
            if graph.order.len() > cap {
                return Ok(None);
            }
        }
        Ok(Some(graph))
    }
}

/// The commits of `tips` that `base` does not reach (`S`), newest first as
/// `rev-list` printed them, with their parents ([`Git::commit_graph`]).
///
/// For a commit `below` that reaches `base` (`base` itself, or one in `S`
/// with `base` among the parents its walk leaves `S` by) and a `head` in
/// `S` (or `base`), `reach(head) − reach(below)` lies inside `S`: a commit
/// outside `S` that `head` reaches is one `base` reaches, so `below` does
/// too. So the walk inside `S` answers it exactly — the commits
/// `rev-list <head> ^<below>` prints. Their order is the order of the
/// whole walk: commits with the same commit time may come in another
/// order than a walk of that range alone (ADR-0037 Amendment 2026-11-29 e).
/// Anything else (a commit outside `S`, a `below` that does not reach
/// `base`) is `None`: not answered here.
#[derive(Debug, Clone)]
pub struct CommitGraph {
    base: ObjectId,
    tips: HashSet<ObjectId>,
    order: Vec<ObjectId>,
    index: HashMap<ObjectId, usize>,
    parents: Vec<Vec<ObjectId>>,
}

impl CommitGraph {
    fn empty(base: &ObjectId) -> Self {
        Self {
            base: base.clone(), // clone: the graph names its base
            tips: HashSet::new(),
            order: Vec::new(),
            index: HashMap::new(),
            parents: Vec::new(),
        }
    }

    /// The base the graph was walked from.
    pub fn base(&self) -> &ObjectId {
        &self.base
    }

    /// The commits of `S` `from` reaches (positions in the walk), and
    /// whether the walk leaves `S` through `base`; `None` for a commit
    /// outside `S` other than `base`.
    fn reach(&self, from: &ObjectId) -> Option<(HashSet<usize>, bool)> {
        if from == &self.base {
            return Some((HashSet::new(), true));
        }
        let start = *self.index.get(from)?;
        let mut seen = HashSet::from([start]);
        let mut stack = vec![start];
        let mut through_base = false;
        while let Some(at) = stack.pop() {
            for parent in self.parents.get(at).into_iter().flatten() {
                match self.index.get(parent) {
                    Some(&p) => {
                        if seen.insert(p) {
                            stack.push(p);
                        }
                    }
                    None => through_base |= parent == &self.base,
                }
            }
        }
        Some((seen, through_base))
    }

    /// The merge base `merge-base <base> <tip>` answers, for one of the
    /// walk's tips in `S`, when the walk decides it: every common ancestor
    /// is reached through a parent the tip's walk leaves `S` by, and each
    /// such parent is a common ancestor — none means no common history
    /// (`Some(None)`), exactly one is the one merge base. More than one
    /// (one may reach another), a tip outside `S` (one `base` reaches — or
    /// an id `rev-list` peeled, such as a tag: review MEDIUM) or a commit
    /// that is no tip: `None`, not decided here.
    pub fn merge_base_of_tip(&self, tip: &ObjectId) -> Option<Option<ObjectId>> {
        if !self.tips.contains(tip) {
            return None;
        }
        let &start = self.index.get(tip)?;
        let (inside, _) = self.reach(tip)?;
        let mut left_by: HashSet<&ObjectId> = HashSet::new();
        for at in inside.iter().copied().chain([start]) {
            for parent in self.parents.get(at).into_iter().flatten() {
                if !self.index.contains_key(parent) {
                    left_by.insert(parent);
                }
            }
        }
        match left_by.len() {
            0 => Some(None),
            1 => left_by.into_iter().next().map(|b| Some(b.clone())), // clone: as above
            _ => None,
        }
    }

    /// `head`'s commits that `below` does not reach, in walk order.
    fn between(&self, head: &ObjectId, below: &ObjectId) -> Option<Vec<usize>> {
        let (low, reaches_base) = self.reach(below)?;
        if !reaches_base {
            return None;
        }
        let (high, _) = self.reach(head)?;
        let mut range: Vec<usize> = high.difference(&low).copied().collect();
        range.sort_unstable();
        Some(range)
    }

    /// [`Git::range_commits`] of `head` above `below` (`Some(None)`: more
    /// than `cap`); `None`: not answered here (type docs).
    pub fn range(
        &self,
        head: &ObjectId,
        below: &ObjectId,
        cap: usize,
    ) -> Option<Option<CommitRange>> {
        let range = self.between(head, below)?;
        if range.len() > cap {
            return Some(None);
        }
        let set: HashSet<&ObjectId> = range.iter().filter_map(|&i| self.order.get(i)).collect();
        let mut commits = Vec::with_capacity(range.len());
        let mut bottoms = Vec::new();
        for &i in &range {
            let (Some(commit), Some(parents)) = (self.order.get(i), self.parents.get(i)) else {
                continue;
            };
            commits.push(commit.clone()); // clone: the range owns its ids
            if !parents.iter().any(|p| set.contains(p)) {
                bottoms.push(commit.clone()); // clone: as above
            }
        }
        Some(Some(CommitRange { commits, bottoms }))
    }

    /// The commit list [`Git::new_commits`] records for an update from
    /// `old` to `new` (both non-zero commits): newest first, at most
    /// [`MAX_LISTED_COMMITS`], all counted, complete. `None`: not answered
    /// here (type docs).
    pub fn new_commits(&self, old: &ObjectId, new: &ObjectId) -> Option<CommitList> {
        let range = self.between(new, old)?;
        Some(CommitList {
            commits: range
                .iter()
                .take(MAX_LISTED_COMMITS)
                .filter_map(|&i| self.order.get(i))
                .map(|c| c.as_str().to_owned())
                .collect(),
            total: range.len() as u64,
            partial: false,
        })
    }
}

#[cfg(test)]
#[path = "batched_tests.rs"]
mod tests;
