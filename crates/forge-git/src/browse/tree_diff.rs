//! `diff-tree --no-renames -r -z --raw <a> <b>` built from the tree
//! objects read through the long-lived `cat-file --batch-command` process
//! (ADR-0037 Amendment 2026-11-30 k), for [`crate::diff_memo`]: the same
//! bytes git prints, so a kept output answers every reader of that memo
//! exactly as git's own output does.
//!
//! - **Same walk as git** (`tree-diff.c`): both trees' entries in their
//!   stored order, compared by `base_name_compare` (a directory's name as
//!   if followed by `/`); an entry the same on both sides (canonical mode
//!   and id) is skipped without reading it; two directories of one name
//!   are walked into (with `-r` a tree itself is never printed); a
//!   directory on one side only is walked whole (every file `D` or `A`);
//!   two files of one name are `M`, or `T` when the type (`S_IFMT`) of the
//!   mode changed. Modes are canonical (`canon_mode`, as `tree-walk.c`
//!   reads them); the missing side is `000000` and the zero id.
//! - **Not answered** (the caller asks git, as before): no long-lived
//!   process, a failed exchange, a missing object or one that is not a
//!   tree, a tree that is not in git's order (or names an entry with a
//!   `/`), any record of a submodule (git may hide those, by the
//!   `.gitmodules` of `HEAD`), more than [`MAX_DIFF_TREES`] trees read, an
//!   output longer than the memo keeps, the deadline.

use std::cmp::Ordering;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use forge_core::{ObjectId, RepoId};

use super::objects::RawEntry;
use super::{Browser, Deadline};
use crate::command::Git;

/// A commit object larger than this is not read (a real one is far
/// smaller).
const MAX_COMMIT_BYTES: u64 = 1024 * 1024;

/// The most tree objects one diff reads (the two roots included).
const MAX_DIFF_TREES: usize = 256;

/// The longest a prime may take: a quarter of the caller's timeout, at
/// most this (review MEDIUM: the caller's git read after a stalled prime
/// still has its own timeout, so a prime adds at most a quarter).
const MAX_PRIME: Duration = Duration::from_secs(2);

const TREE: u32 = 0o040_000;
const GITLINK: u32 = 0o160_000;
const S_IFMT: u32 = 0o170_000;

fn is_dir(mode: u32) -> bool {
    mode == TREE
}

/// git's `base_name_compare`: the bytes, then a directory's name as if
/// followed by `/` (and any other name by NUL).
pub(super) fn name_order(a: &RawEntry, b: &RawEntry) -> Ordering {
    let n = a.name.len().min(b.name.len());
    let head = a.name.get(..n).cmp(&b.name.get(..n));
    if head != Ordering::Equal {
        return head;
    }
    let end = |e: &RawEntry| {
        e.name
            .get(n)
            .copied()
            .unwrap_or(if is_dir(e.mode) { b'/' } else { 0 })
    };
    end(a).cmp(&end(b))
}

/// Whether `entries` are in git's order with no two alike and no name
/// with a `/` (a tree git wrote always is; anything else is left to git).
fn in_git_order(entries: &[RawEntry]) -> bool {
    entries.iter().all(|e| !e.name.contains(&b'/'))
        && entries
            .windows(2)
            .all(|w| matches!(w, [x, y] if name_order(x, y) == Ordering::Less))
}

/// One level of the walk: the two trees at `prefix` and where each stands.
struct Level {
    prefix: Vec<u8>,
    old: Arc<Vec<RawEntry>>,
    new: Arc<Vec<RawEntry>>,
    i: usize,
    j: usize,
}

/// The output being built, bounded.
struct Out {
    bytes: Vec<u8>,
    zero: String,
    max: usize,
}

impl Out {
    /// One record: `:<mode> <mode> <id> <id> <status>` NUL `<path>` NUL.
    /// `None`: a submodule, or past the bound (git answers then).
    fn record(
        &mut self,
        old: Option<&RawEntry>,
        new: Option<&RawEntry>,
        path: &[u8],
    ) -> Option<()> {
        let (om, oid) = old.map_or((0, self.zero.as_str()), |e| (e.mode, e.oid.as_str()));
        let (nm, nid) = new.map_or((0, self.zero.as_str()), |e| (e.mode, e.oid.as_str()));
        if om == GITLINK || nm == GITLINK {
            return None;
        }
        let status = match (old, new) {
            (None, _) => 'A',
            (_, None) => 'D',
            _ if (om & S_IFMT) != (nm & S_IFMT) => 'T',
            _ => 'M',
        };
        let head = format!(":{om:06o} {nm:06o} {oid} {nid} {status}");
        if self.bytes.len() + head.len() + path.len() + 2 > self.max {
            return None;
        }
        self.bytes.extend_from_slice(head.as_bytes());
        self.bytes.push(0);
        self.bytes.extend_from_slice(path);
        self.bytes.push(0);
        Some(())
    }
}

fn joined(prefix: &[u8], name: &[u8]) -> Vec<u8> {
    let mut path = Vec::with_capacity(prefix.len() + name.len() + 1);
    path.extend_from_slice(prefix);
    if !prefix.is_empty() {
        path.push(b'/');
    }
    path.extend_from_slice(name);
    path
}

impl Browser {
    /// A tree's entries for the diff walk (`None`: not answered, module
    /// docs); counts the trees read.
    async fn diff_tree_of(
        &self,
        repo: RepoId,
        dir: &Path,
        tree: &str,
        read: &mut usize,
        deadline: Deadline,
    ) -> Option<Arc<Vec<RawEntry>>> {
        *read += 1;
        if *read > MAX_DIFF_TREES {
            return None;
        }
        let entries = self.fast_raw_tree(repo, dir, tree, deadline).await?;
        in_git_order(&entries).then_some(entries)
    }

    /// `diff-tree --no-renames -r -z --raw <old> <new>` as git prints it
    /// (module docs), at most `max` bytes. `old` and `new`: commit or tree
    /// ids. `None`: not answered.
    pub(super) async fn fast_raw_diff(
        &self,
        repo: RepoId,
        dir: &Path,
        (old, new): (&str, &str),
        max: usize,
        deadline: Deadline,
    ) -> Option<Vec<u8>> {
        self.batch.as_ref()?;
        let old_root = self.fast_root_tree(repo, dir, old, deadline).await?;
        let new_root = self.fast_root_tree(repo, dir, new, deadline).await?;
        let mut out = Out {
            bytes: Vec::new(),
            zero: "0".repeat(old_root.len()),
            max,
        };
        if old_root.len() != new_root.len() {
            return None;
        }
        if old_root == new_root {
            return Some(out.bytes);
        }
        let mut read = 0usize;
        let empty: Arc<Vec<RawEntry>> = Arc::new(Vec::new());
        let mut stack = vec![Level {
            prefix: Vec::new(),
            old: self
                .diff_tree_of(repo, dir, &old_root, &mut read, deadline)
                .await?,
            new: self
                .diff_tree_of(repo, dir, &new_root, &mut read, deadline)
                .await?,
            i: 0,
            j: 0,
        }];
        while let Some(top) = stack.last_mut() {
            let (a, b) = (top.old.get(top.i).cloned(), top.new.get(top.j).cloned()); // clone: read after the borrow
            let order = match (&a, &b) {
                (None, None) => {
                    stack.pop();
                    continue;
                }
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (Some(a), Some(b)) => name_order(a, b),
            };
            match order {
                Ordering::Less => top.i += 1,
                Ordering::Greater => top.j += 1,
                Ordering::Equal => {
                    top.i += 1;
                    top.j += 1;
                }
            }
            let (a, b) = match order {
                Ordering::Less => (a, None),
                Ordering::Greater => (None, b),
                Ordering::Equal => (a, b),
            };
            let name = match (&a, &b) {
                (Some(e), _) | (None, Some(e)) => e.name.clone(), // clone: the path is built below
                (None, None) => continue,
            };
            let path = joined(&top.prefix, &name);
            if let (Some(x), Some(y)) = (&a, &b) {
                if x.mode == y.mode && x.oid == y.oid {
                    continue;
                }
            }
            let old_dir = a.as_ref().is_some_and(|e| is_dir(e.mode));
            let new_dir = b.as_ref().is_some_and(|e| is_dir(e.mode));
            if !old_dir && !new_dir {
                out.record(a.as_ref(), b.as_ref(), &path)?;
                continue;
            }
            // Same name, so both are directories, or the one side is.
            let sub_old = match &a {
                Some(e) => {
                    self.diff_tree_of(repo, dir, &e.oid, &mut read, deadline)
                        .await?
                }
                None => Arc::clone(&empty),
            };
            let sub_new = match &b {
                Some(e) => {
                    self.diff_tree_of(repo, dir, &e.oid, &mut read, deadline)
                        .await?
                }
                None => Arc::clone(&empty),
            };
            stack.push(Level {
                prefix: path,
                old: sub_old,
                new: sub_new,
                i: 0,
                j: 0,
            });
        }
        Some(out.bytes)
    }

    /// The parents of the commit `commit` as git's history walk sees them,
    /// read through the long-lived process (ADR-0037 Amendment 2026-11-30
    /// k: a one-commit head's range). `None`: not answered (no process, a
    /// failed exchange, not a commit, a header it cannot read, the slots
    /// busy, `timeout`) — and always for a repository with grafts or a
    /// shallow file (`info/grafts`, `shallow`), where the walk's parents
    /// are not the commit's. Replace refs are off for every forge git.
    pub async fn commit_parents_kept(
        &self,
        repo: RepoId,
        commit: &ObjectId,
        timeout: Duration,
    ) -> Option<Vec<ObjectId>> {
        self.batch.as_ref()?;
        let dir = self.storage.existing(repo).ok()?;
        if dir.join("info").join("grafts").exists() || dir.join("shallow").exists() {
            return None;
        }
        let deadline = Deadline::new(timeout.min(MAX_PRIME).min(self.limits.timeout));
        let _slot = self.claim(repo, deadline).await.ok()?;
        let contents = self
            .batch_contents(repo, &dir, commit.as_str(), MAX_COMMIT_BYTES, deadline)
            .await?;
        let crate::batch::Contents::Found { kind, data } = contents else {
            return None;
        };
        if kind != "commit" {
            return None;
        }
        let mut lines = data.split(|b| *b == b'\n');
        let tree = lines.next()?.strip_prefix(b"tree ")?;
        let tree = std::str::from_utf8(tree).ok()?;
        if tree.len() != commit.as_str().len() || ObjectId::parse(tree).is_err() {
            return None;
        }
        let mut parents = Vec::new();
        for line in lines {
            let Some(hex) = line.strip_prefix(b"parent ") else {
                break;
            };
            let hex = std::str::from_utf8(hex).ok()?;
            if hex.len() != commit.as_str().len() {
                return None;
            }
            parents.push(ObjectId::parse(hex).ok()?);
        }
        Some(parents)
    }

    /// Have `git` keep the complete `diff-tree --no-renames -r -z --raw
    /// <base> <head>` of `repo` ([`crate::diff_memo`]), built through this
    /// browser's long-lived process when git has not answered it yet
    /// (ADR-0037 Amendment 2026-11-30 k): the next
    /// [`Git::changed_path_entries`], [`Git::changed_paths`] or
    /// [`Git::deleted_paths`] of that pair on `git` (or a clone) then
    /// starts no git process. `true`: kept (now or before). `false`: not
    /// answered here (module docs: the caller's read asks git, as before;
    /// debug `forge.git.diff_unwalked` says why). It takes at most a
    /// quarter of `timeout` (and [`MAX_PRIME`]), the slot wait included.
    pub async fn prime_raw_diff(
        &self,
        git: &Git,
        repo: RepoId,
        (base, head): (&ObjectId, &ObjectId),
        timeout: Duration,
    ) -> bool {
        if self.batch.is_none() {
            return false;
        }
        let Ok(dir) = self.storage.existing(repo) else {
            return false;
        };
        if git.diffs_known.has(&dir, base, head) {
            return true;
        }
        let unwalked = |reason: &'static str| {
            tracing::debug!(
                target: "forge_git",
                event = "forge.git.diff_unwalked",
                repo_id = repo.get(),
                base = base.as_str(),
                head = head.as_str(),
                reason,
                "tree diff not built from the long-lived process; git is asked"
            );
            false
        };
        let total = (timeout / 4).min(MAX_PRIME).min(self.limits.timeout);
        let deadline = Deadline::new(total);
        let Ok(_slot) = self.claim(repo, deadline).await else {
            return unwalked("busy");
        };
        let max = crate::diff_memo::MAX_KEPT_BYTES;
        let Some(raw) = self
            .fast_raw_diff(repo, &dir, (base.as_str(), head.as_str()), max, deadline)
            .await
        else {
            return unwalked("not_answered");
        };
        git.diffs_known.put(&dir, base, head, &raw);
        tracing::debug!(
            target: "forge_git",
            event = "forge.git.diff_walked",
            repo_id = repo.get(),
            base = base.as_str(),
            head = head.as_str(),
            bytes = raw.len(),
            "tree diff built from the long-lived process (no process started)"
        );
        true
    }
}
