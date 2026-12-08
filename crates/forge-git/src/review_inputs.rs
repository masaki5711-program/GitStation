//! The git facts approvals and CODEOWNERS are decided on (M3 R5, ADR-0024
//! §8.3, §9). Each call is bounded by its caller's timeout and an output
//! cap; nothing here decides what a fact means:
//!
//! - [`Git::changed_paths`]: `diff-tree --no-renames -r -z --name-only
//!   --end-of-options <base> <head>` — every changed path, renames counted
//!   as a deletion and an addition (both owners are needed). Never the
//!   display diff (`browse::diff`: limits, rename detection). An output
//!   past the cap or more than `max_paths` paths is
//!   [`ChangedPaths::TooMany`]; a path that is not UTF-8 is
//!   [`ChangedPaths::NonUtf8`] (a glob cannot be matched against it: the
//!   caller fails closed).
//! - [`Git::changed_path_entries`] (plan 18 S4): the same diff with `--raw` —
//!   each changed path with whether it is gone on the new side and whether
//!   either side is a symbolic link or a submodule — as the input of
//!   forge-core's `merge_paths::PathSet`. A cut output, more than
//!   `max_paths` entries or a path that is not UTF-8 is an incomplete set
//!   (`Err(Incomplete)`), never a shorter complete one.
//! - [`Git::range_commits`]: `rev-list --parents -n <cap+1> --end-of-options
//!   <head> [^<base>]` — the commits of the range, or `None` when there are
//!   more than the cap.
//! - [`Git::codeowners_file`]: the CODEOWNERS file of a commit
//!   (`.forge/CODEOWNERS`, else `CODEOWNERS`) through `ls-tree -z` and
//!   `cat-file blob` with a size cap.

use std::path::Path;
use std::time::Duration;

use forge_core::merge_paths::{ChangedPath, Incomplete, SET_BYTES_MAX};
use forge_core::{ObjectId, RepoId};
use forge_errors::{ErrorCode, ForgeError};

use crate::command::Git;
use crate::revision::Revision;
use crate::storage::StorageRoot;

/// The CODEOWNERS locations, first found wins (ADR-0024 §9).
pub const CODEOWNERS_PATHS: [&str; 2] = [".forge/CODEOWNERS", "CODEOWNERS"];

/// The changed paths between two commits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChangedPaths {
    /// Every changed path (sorted as git prints them).
    Complete(Vec<String>),
    /// More paths than the cap (or more output than its byte cap).
    TooMany,
    /// A changed path is not UTF-8.
    NonUtf8,
}

/// The commits of a range and its bottoms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitRange {
    /// Newest first.
    pub commits: Vec<ObjectId>,
    /// The commits none of whose parents is in the range.
    pub bottoms: Vec<ObjectId>,
}

/// A CODEOWNERS file as read from a commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodeownersFile {
    /// Neither location holds an entry.
    Absent,
    /// The file (`path`: which location) and its bytes.
    Found { path: &'static str, bytes: Vec<u8> },
    /// The entry is larger than `max_bytes`.
    TooLarge { path: &'static str },
    /// The entry is not a regular file (a directory, a symlink, a
    /// submodule).
    NotAFile { path: &'static str },
}

fn unexpected(subcommand: &'static str, reason: &'static str) -> ForgeError {
    ForgeError::new(ErrorCode::GitProcessFailed)
        .with_context("subcommand", subcommand)
        .with_context("reason", reason)
}

/// The NUL-terminated records of `stdout` (a cut last record is dropped
/// by the caller through `truncated`), read in place: no second list of
/// the output is built.
fn records(stdout: &[u8]) -> impl Iterator<Item = &[u8]> {
    // What follows the final NUL — empty for a complete output — is not a
    // record; an output without a NUL has none.
    let complete = stdout
        .iter()
        .rposition(|b| *b == 0)
        .and_then(|last| stdout.get(..last));
    complete
        .into_iter()
        .flat_map(|bytes| bytes.split(|b| *b == 0))
}

/// Bytes of one `--raw -z` entry without its path: two modes, two object
/// ids (sha256 at the longest), a status and two NULs — under 150.
const RAW_ENTRY_BYTES: usize = 160;

/// Bytes of a `changed_path_entries` listing read at most, whatever the
/// path cap (plan 18 S4, review: the listing is held in memory, twice per
/// mergeability check and once per landing, by concurrent jobs).
const ENTRY_LISTING_CEILING: usize = 4 * 1024 * 1024;

/// Bytes of a `changed_path_entries` listing of at most `max_paths`
/// entries read at most: the raw fields of `max_paths` entries and
/// [`SET_BYTES_MAX`] bytes of paths — a set with more path bytes is
/// incomplete anyway (`PathSet::build` counts every file key against that
/// budget) — never more than [`ENTRY_LISTING_CEILING`]. About 1.8 MiB at
/// the default `review.paths_max` (5000); the ceiling only matters near
/// the largest cap (20 000).
fn entry_listing_cap(max_paths: usize) -> usize {
    max_paths
        .saturating_mul(RAW_ENTRY_BYTES)
        .saturating_add(SET_BYTES_MAX)
        .clamp(8192, ENTRY_LISTING_CEILING)
}

/// One `--raw` line (`:<old mode> <new mode> <old id> <new id> <status>`):
/// (the path is gone on the new side, either side is a symbolic link or a
/// submodule).
fn parse_raw(raw: &[u8]) -> Result<(bool, bool), ForgeError> {
    let bad = || unexpected("diff-tree", "raw_entry_malformed");
    let line = std::str::from_utf8(raw).map_err(|_| bad())?;
    let mut parts = line.strip_prefix(':').ok_or_else(bad)?.split(' ');
    let (Some(old_mode), Some(new_mode), Some(_), Some(_), Some(status), None) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) else {
        return Err(bad());
    };
    let mode = |m: &str| m.len() == 6 && m.bytes().all(|b| b.is_ascii_digit());
    if !mode(old_mode) || !mode(new_mode) || status.is_empty() {
        return Err(bad());
    }
    let special = |m: &str| m == "120000" || m == "160000";
    Ok((
        status.starts_with('D'),
        special(old_mode) || special(new_mode),
    ))
}

/// The paths of a complete `--name-only -z` output, at most `max_paths`.
fn paths_of(stdout: &[u8], max_paths: usize) -> ChangedPaths {
    let mut paths = Vec::new();
    for record in records(stdout) {
        if paths.len() >= max_paths {
            return ChangedPaths::TooMany;
        }
        match std::str::from_utf8(record) {
            Ok(p) => paths.push(p.to_owned()),
            Err(_) => return ChangedPaths::NonUtf8,
        }
    }
    ChangedPaths::Complete(paths)
}

impl Git {
    fn repo_dir(storage: &StorageRoot, id: RepoId) -> Result<std::path::PathBuf, ForgeError> {
        storage.existing(id)
    }

    /// Every path changed between `base` and `head` (module docs).
    pub async fn changed_paths(
        &self,
        storage: &StorageRoot,
        id: RepoId,
        base: &ObjectId,
        head: &ObjectId,
        max_paths: usize,
        timeout: Duration,
    ) -> Result<ChangedPaths, ForgeError> {
        self.diff_tree_paths(storage, id, (base, head), None, max_paths, timeout)
            .await
    }

    /// The paths deleted between `base` and `head` (`--diff-filter=D`,
    /// renames counted as a deletion; M3 X6: the conflict scan's directory
    /// renames), as [`Git::changed_paths`].
    pub async fn deleted_paths(
        &self,
        storage: &StorageRoot,
        id: RepoId,
        base: &ObjectId,
        head: &ObjectId,
        max_paths: usize,
        timeout: Duration,
    ) -> Result<ChangedPaths, ForgeError> {
        self.diff_tree_paths(
            storage,
            id,
            (base, head),
            Some("--diff-filter=D"),
            max_paths,
            timeout,
        )
        .await
    }

    async fn diff_tree_paths(
        &self,
        storage: &StorageRoot,
        id: RepoId,
        (base, head): (&ObjectId, &ObjectId),
        filter: Option<&'static str>,
        max_paths: usize,
        timeout: Duration,
    ) -> Result<ChangedPaths, ForgeError> {
        let repo = Self::repo_dir(storage, id)?;
        // 4 KiB per path at most, plus the NUL.
        let cap = max_paths.saturating_mul(4097).max(4096);
        // ADR-0037 Amendment 2026-11-30 j: the names of a kept complete
        // `--raw` output of the same diff are git's `--name-only` answer
        // (the same records in the same order; cut at the same cap).
        let kept = self
            .diffs_known
            .get(&repo, base, head)
            .and_then(|raw| match filter {
                None => crate::diff_memo::names_of(&raw, false),
                Some("--diff-filter=D") => crate::diff_memo::names_of(&raw, true),
                Some(_) => None,
            });
        if let Some(names) = kept {
            if names.len() > cap.min(self.config().max_output_bytes) {
                return Ok(ChangedPaths::TooMany);
            }
            return Ok(paths_of(&names, max_paths));
        }
        let mut command = self
            .command("diff-tree")
            .arg("--no-renames")
            .arg("-r")
            .arg("-z")
            .arg("--name-only");
        if let Some(filter) = filter {
            command = command.arg(filter);
        }
        let (output, truncated) = command
            .revision(Revision::object_id(base.as_str())?)
            .revision(Revision::object_id(head.as_str())?)
            .repo(&repo)
            .timeout(timeout)
            .output_truncated(cap)
            .await
            .map_err(|e| e.with_context("repo_id", id.get()))?;
        if truncated {
            return Ok(ChangedPaths::TooMany);
        }
        Ok(paths_of(&output.stdout, max_paths))
    }

    /// The entries changed between `base` and `head` — commits or trees —
    /// without rename detection (module docs): `diff-tree --no-renames -r
    /// -z --raw --end-of-options <base> <head>`. `Ok(Err(_))`: the listing
    /// is not complete (why) — more entries than `max_paths`
    /// (`too_many`), or more bytes than [`entry_listing_cap`] reads
    /// (`too_large`: git is stopped there, nothing longer is held);
    /// `Err`: git failed.
    pub async fn changed_path_entries(
        &self,
        storage: &StorageRoot,
        id: RepoId,
        base: &ObjectId,
        head: &ObjectId,
        max_paths: usize,
        timeout: Duration,
    ) -> Result<Result<Vec<ChangedPath>, Incomplete>, ForgeError> {
        let repo = Self::repo_dir(storage, id)?;
        let cap = entry_listing_cap(max_paths).min(self.config().max_output_bytes);
        // ADR-0037 Amendment 2026-11-30 j: a complete output of the same
        // diff is git's answer again (`crate::diff_memo`).
        let kept = self.diffs_known.get(&repo, base, head);
        let output: std::sync::Arc<[u8]> = match kept {
            Some(raw) => {
                if raw.len() > cap {
                    return Ok(Err(Incomplete::TooLarge));
                }
                raw
            }
            None => {
                let (output, truncated) = self
                    .command("diff-tree")
                    .arg("--no-renames")
                    .arg("-r")
                    .arg("-z")
                    .arg("--raw")
                    .revision(Revision::object_id(base.as_str())?)
                    .revision(Revision::object_id(head.as_str())?)
                    .repo(&repo)
                    .timeout(timeout)
                    .output_truncated(cap)
                    .await
                    .map_err(|e| e.with_context("repo_id", id.get()))?;
                if truncated {
                    // Longer than the bound: incomplete, never a shorter list.
                    return Ok(Err(Incomplete::TooLarge));
                }
                self.diffs_known.put(&repo, base, head, &output.stdout);
                std::sync::Arc::from(output.stdout)
            }
        };
        let mut entries = Vec::new();
        let mut fields = records(&output);
        while let Some(raw) = fields.next() {
            let Some(path) = fields.next() else {
                return Err(unexpected("diff-tree", "raw_entry_without_path"));
            };
            if entries.len() >= max_paths {
                return Ok(Err(Incomplete::TooMany));
            }
            let (deleted, special) = parse_raw(raw)?;
            let Ok(path) = std::str::from_utf8(path) else {
                return Ok(Err(Incomplete::NonUtf8));
            };
            entries.push(ChangedPath {
                path: path.to_owned(),
                deleted,
                special,
            });
        }
        Ok(Ok(entries))
    }

    /// The commits reachable from `head` and not from `base` (`None`: the
    /// whole history of `head`), newest first, with the range's bottoms
    /// (its commits none of whose parents is in the range: a commit reaches
    /// the range exactly when it reaches a bottom); `None` when there are
    /// more than `cap`.
    pub async fn range_commits(
        &self,
        storage: &StorageRoot,
        id: RepoId,
        base: Option<&ObjectId>,
        head: &ObjectId,
        cap: usize,
        timeout: Duration,
    ) -> Result<Option<CommitRange>, ForgeError> {
        let repo = Self::repo_dir(storage, id)?;
        let mut command = self
            .command("rev-list")
            .arg("--parents")
            .arg("-n")
            .arg_owned(cap.saturating_add(1).to_string())
            .revision(Revision::object_id(head.as_str())?);
        if let Some(base) = base {
            command = command.revision(Revision::object_id(base.as_str())?.excluding());
        }
        let output = command
            .repo(&repo)
            .timeout(timeout)
            .output()
            .await
            .map_err(|e| e.with_context("repo_id", id.get()))?;
        let mut rows: Vec<(ObjectId, Vec<ObjectId>)> = Vec::new();
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let mut ids = line.split_ascii_whitespace().map(|raw| {
                ObjectId::parse(raw).map_err(|_| unexpected("rev-list", "unexpected_output"))
            });
            let Some(commit) = ids.next() else {
                continue;
            };
            let parents = ids.collect::<Result<Vec<_>, _>>()?;
            rows.push((commit?, parents));
        }
        if rows.len() > cap {
            return Ok(None);
        }
        let set: std::collections::BTreeSet<&ObjectId> = rows.iter().map(|(c, _)| c).collect();
        let bottoms = rows
            .iter()
            .filter(|(_, parents)| !parents.iter().any(|p| set.contains(p)))
            .map(|(c, _)| c.clone()) // clone: the range owns its ids
            .collect();
        Ok(Some(CommitRange {
            commits: rows.into_iter().map(|(c, _)| c).collect(),
            bottoms,
        }))
    }

    /// The commits `to` reaches and `from` does not (`rev-list --parents
    /// -n <cap+1> <to> ^<from>`), when `from` is an ancestor of `to`
    /// (ADR-0037 Amendment 2026-11-30 k: a target branch that moved
    /// forward). `None`: `from` is not an ancestor of `to`, or more than
    /// `cap` commits. Exact: `from` is an ancestor of `to` (and not `to`)
    /// exactly when one of those commits has `from` as a parent — the
    /// commit right after `from` on a path from `to` down to it is one, and
    /// a commit of the list with `from` as a parent makes `to` reach it.
    pub async fn moved_since(
        &self,
        storage: &StorageRoot,
        id: RepoId,
        (from, to): (&ObjectId, &ObjectId),
        cap: usize,
        timeout: Duration,
    ) -> Result<Option<Vec<ObjectId>>, ForgeError> {
        if from == to {
            return Ok(Some(Vec::new()));
        }
        let repo = Self::repo_dir(storage, id)?;
        let output = self
            .command("rev-list")
            .arg("--parents")
            .arg("-n")
            .arg_owned(cap.saturating_add(1).to_string())
            .revision(Revision::object_id(to.as_str())?)
            .revision(Revision::object_id(from.as_str())?.excluding())
            .repo(&repo)
            .timeout(timeout)
            .output()
            .await
            .map_err(|e| e.with_context("repo_id", id.get()))?;
        let mut commits = Vec::new();
        let mut child_of_from = false;
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let mut ids = line.split_ascii_whitespace().map(|raw| {
                ObjectId::parse(raw).map_err(|_| unexpected("rev-list", "unexpected_output"))
            });
            let Some(commit) = ids.next() else {
                continue;
            };
            for parent in ids {
                child_of_from |= &parent? == from;
            }
            commits.push(commit?);
        }
        if commits.len() > cap || !child_of_from {
            return Ok(None);
        }
        Ok(Some(commits))
    }

    /// The CODEOWNERS file of `commit` (module docs), at most `max_bytes`.
    pub async fn codeowners_file(
        &self,
        storage: &StorageRoot,
        id: RepoId,
        commit: &ObjectId,
        max_bytes: usize,
        timeout: Duration,
    ) -> Result<CodeownersFile, ForgeError> {
        let repo = Self::repo_dir(storage, id)?;
        let listed = self
            .command("ls-tree")
            .arg("-z")
            .revision(Revision::object_id(commit.as_str())?)
            .path(CODEOWNERS_PATHS[0])
            .path(CODEOWNERS_PATHS[1])
            .repo(&repo)
            .timeout(timeout)
            .output()
            .await
            .map_err(|e| e.with_context("repo_id", id.get()))?;
        let entries = parse_ls_tree(&listed.stdout)?;
        for path in CODEOWNERS_PATHS {
            let Some((mode, kind, oid)) = entries
                .iter()
                .find(|(_, _, _, p)| p == path)
                .map(|(mode, kind, oid, _)| (mode.as_str(), kind.as_str(), oid))
            else {
                continue;
            };
            if kind != "blob" || !matches!(mode, "100644" | "100755") {
                return Ok(CodeownersFile::NotAFile { path });
            }
            return self
                .blob_capped(&repo, id, oid, path, max_bytes, timeout)
                .await;
        }
        Ok(CodeownersFile::Absent)
    }

    /// The file `path` of `commit` (plan 16 §11.5 P4: the agent lock the
    /// merge gate reads while community parts are forbidden), at most
    /// `max_bytes`; the same outcomes as [`Self::codeowners_file`].
    pub async fn file_at(
        &self,
        storage: &StorageRoot,
        id: RepoId,
        commit: &ObjectId,
        path: &'static str,
        max_bytes: usize,
        timeout: Duration,
    ) -> Result<CodeownersFile, ForgeError> {
        let repo = Self::repo_dir(storage, id)?;
        let listed = self
            .command("ls-tree")
            .arg("-z")
            .revision(Revision::object_id(commit.as_str())?)
            .path(path)
            .repo(&repo)
            .timeout(timeout)
            .output()
            .await
            .map_err(|e| e.with_context("repo_id", id.get()))?;
        let entries = parse_ls_tree(&listed.stdout)?;
        let Some((mode, kind, oid)) = entries
            .iter()
            .find(|(_, _, _, p)| p == path)
            .map(|(mode, kind, oid, _)| (mode.as_str(), kind.as_str(), oid))
        else {
            return Ok(CodeownersFile::Absent);
        };
        if kind != "blob" || !matches!(mode, "100644" | "100755") {
            return Ok(CodeownersFile::NotAFile { path });
        }
        self.blob_capped(&repo, id, oid, path, max_bytes, timeout)
            .await
    }

    async fn blob_capped(
        &self,
        repo: &Path,
        id: RepoId,
        oid: &ObjectId,
        path: &'static str,
        max_bytes: usize,
        timeout: Duration,
    ) -> Result<CodeownersFile, ForgeError> {
        let (output, truncated) = self
            .command("cat-file")
            .arg("blob")
            .revision(Revision::object_id(oid.as_str())?)
            .repo(repo)
            .timeout(timeout)
            .output_truncated(max_bytes.saturating_add(1))
            .await
            .map_err(|e| e.with_context("repo_id", id.get()))?;
        if truncated || output.stdout.len() > max_bytes {
            return Ok(CodeownersFile::TooLarge { path });
        }
        Ok(CodeownersFile::Found {
            path,
            bytes: output.stdout,
        })
    }
}

/// `ls-tree -z` records: `<mode> SP <type> SP <oid> TAB <path>`.
fn parse_ls_tree(stdout: &[u8]) -> Result<Vec<(String, String, ObjectId, String)>, ForgeError> {
    let mut out = Vec::new();
    for record in records(stdout) {
        let text = String::from_utf8_lossy(record);
        let (meta, path) = text
            .split_once('\t')
            .ok_or_else(|| unexpected("ls-tree", "unexpected_output"))?;
        let mut parts = meta.split(' ');
        let (Some(mode), Some(kind), Some(oid)) = (parts.next(), parts.next(), parts.next()) else {
            return Err(unexpected("ls-tree", "unexpected_output"));
        };
        let oid = ObjectId::parse(oid).map_err(|_| unexpected("ls-tree", "unexpected_output"))?;
        out.push((mode.to_owned(), kind.to_owned(), oid, path.to_owned()));
    }
    Ok(out)
}

#[cfg(test)]
#[path = "review_inputs_tests.rs"]
mod tests;
