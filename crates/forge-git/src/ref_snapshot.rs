//! One read of the refs a piece of work needs, handed to its steps (merge
//! load test 2026-11-29 §15, ADR-0037 Amendment 2026-11-29 d): the prepare
//! job read the target branch's tip four times, the source branch's once
//! and its merge request's hidden refs once — six `for-each-ref`
//! processes for values that one process answers.
//!
//! [`Git::read_ref_snapshot`] runs ONE `for-each-ref` for a few validated
//! patterns (each matches itself and the refs below it, whole components,
//! as [`Git::read_refs`]). The snapshot answers only for names its
//! patterns cover: [`RefSnapshot::tip`] is `None` for any other name, and
//! the caller then reads git itself. A covered name absent from the output
//! does not exist (at the time of the read).
//!
//! A snapshot is a point in time, never refreshed: refs move. It is for
//! one job's reads **before that job writes** the refs it covers (its
//! users say why each read may be that old); a step that needs a ref
//! after a write — its own or another writer's — reads git again.

use std::collections::BTreeMap;
use std::time::Duration;

use forge_core::{ObjectId, RefName, RepoId};
use forge_errors::{ErrorCode, ForgeError};

use crate::browse::{RefLookup, ResolvedRev, Target};
use crate::command::Git;
use crate::storage::StorageRoot;

/// One ref of a [`RefSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotRef {
    pub oid: ObjectId,
    /// The object is a commit (`%(objecttype)`; a branch may point at
    /// anything a direct `update-ref` wrote).
    pub commit: bool,
}

/// The refs below some patterns at one moment (module docs).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RefSnapshot {
    patterns: Vec<RefName>,
    refs: BTreeMap<RefName, SnapshotRef>,
}

fn unexpected() -> ForgeError {
    ForgeError::new(ErrorCode::GitProcessFailed)
        .with_context("subcommand", "for-each-ref")
        .with_context("reason", "unexpected_output")
}

/// Whether `pattern` matches `name` as for-each-ref does: the name itself,
/// or a ref below it (whole components).
fn covers(pattern: &RefName, name: &RefName) -> bool {
    let (p, n) = (pattern.as_str(), name.as_str());
    n == p || n.strip_prefix(p).is_some_and(|rest| rest.starts_with('/'))
}

impl RefSnapshot {
    /// Whether the snapshot answers for `name`.
    pub fn covers(&self, name: &RefName) -> bool {
        self.patterns.iter().any(|p| covers(p, name))
    }

    /// `name`'s value at the read: `None` when the snapshot does not cover
    /// it (ask git), `Some(None)` when it did not exist.
    pub fn tip(&self, name: &RefName) -> Option<Option<&SnapshotRef>> {
        self.covers(name).then(|| self.refs.get(name))
    }

    /// The object `name` pointed to (any type), as [`Git::read_ref`]
    /// answers; `None` when not covered.
    pub fn object(&self, name: &RefName) -> Option<Option<ObjectId>> {
        self.tip(name).map(|r| r.map(|r| r.oid.clone())) // clone: the caller owns its id
    }

    /// A branch as [`crate::browse::Browser::find_ref`] answers it, when
    /// the snapshot can: a covered `refs/heads/…` name that was absent
    /// (`Missing`) or at a commit (`Commit`). `None` otherwise — not
    /// covered, not a branch, or at another object (the browser peels and
    /// classifies it): ask the browser.
    pub fn branch_lookup(&self, name: &RefName) -> Option<RefLookup> {
        if !name.as_str().starts_with("refs/heads/") {
            return None;
        }
        match self.tip(name)? {
            None => Some(RefLookup::Missing),
            Some(r) if r.commit => Some(RefLookup::Commit(ResolvedRev {
                target: Target::Branch(name.clone()), // clone: the answer owns its name
                commit: r.oid.as_str().to_owned(),
            })),
            Some(_) => None,
        }
    }

    /// Stop answering for `pattern` and the refs below it (the caller
    /// wrote them: a later read of those must ask git).
    pub fn forget(&mut self, pattern: &RefName) {
        self.patterns.retain(|p| p != pattern);
        self.refs.retain(|n, _| !covers(pattern, n));
    }

    /// [`Self::forget`] `pattern`, but keep answering for `keep` (a ref
    /// below it the caller did NOT write) with its value at the read
    /// (ADR-0037 Amendment 2026-11-30 j: the version sync writes a merge
    /// request's version refs, never its merge ref). Nothing is kept when
    /// `keep` was not covered.
    pub fn forget_but(&mut self, pattern: &RefName, keep: &RefName) {
        let kept = covers(pattern, keep)
            .then(|| self.tip(keep).map(|r| r.cloned()))
            .flatten();
        self.forget(pattern);
        if let Some(value) = kept {
            self.patterns.push(keep.clone()); // clone: the snapshot owns its patterns
            if let Some(r) = value {
                self.refs.insert(keep.clone(), r); // clone: as above
            }
        }
    }

    /// Every ref below `pattern` (as [`Git::read_refs`] answers), when
    /// `pattern` is one the snapshot was read with; `None` otherwise.
    pub fn below(&self, pattern: &RefName) -> Option<BTreeMap<RefName, ObjectId>> {
        if !self.patterns.contains(pattern) {
            return None;
        }
        Some(
            self.refs
                .iter()
                .filter(|(n, _)| covers(pattern, n))
                .map(|(n, r)| (n.clone(), r.oid.clone())) // clone: the caller owns the map
                .collect(),
        )
    }
}

impl Git {
    /// The refs matching any of `patterns` in ONE `for-each-ref` (module
    /// docs). No patterns: an empty snapshot, git does not run. Every line
    /// is parsed back (anything else is `FG-GIT-0003
    /// reason=unexpected_output`, never skipped); the caller's timeout
    /// (`FG-GIT-0002`).
    pub async fn read_ref_snapshot(
        &self,
        storage: &StorageRoot,
        id: RepoId,
        patterns: &[RefName],
        timeout: Duration,
    ) -> Result<RefSnapshot, ForgeError> {
        let mut snapshot = RefSnapshot {
            patterns: patterns.to_vec(),
            refs: BTreeMap::new(),
        };
        if patterns.is_empty() {
            return Ok(snapshot);
        }
        let repo = storage.existing(id)?;
        let mut cmd = self
            .command("for-each-ref")
            .arg("--format=%(objectname) %(objecttype) %(refname)");
        for p in patterns {
            cmd = cmd.revision(p);
        }
        let out = cmd.repo(&repo).timeout(timeout).output().await?;
        let text = String::from_utf8(out.stdout).map_err(|_| unexpected())?;
        for line in text.lines().filter(|l| !l.is_empty()) {
            let mut parts = line.splitn(3, ' ');
            let (Some(oid), Some(kind), Some(name)) = (parts.next(), parts.next(), parts.next())
            else {
                return Err(unexpected());
            };
            let oid = ObjectId::parse(oid).map_err(|_| unexpected())?;
            let name = RefName::parse(name).map_err(|_| unexpected())?;
            snapshot.refs.insert(
                name,
                SnapshotRef {
                    oid,
                    commit: kind == "commit",
                },
            );
        }
        Ok(snapshot)
    }
}

// Tests: `refs_tests.rs` (the same real-git fixture as `read_refs`).
