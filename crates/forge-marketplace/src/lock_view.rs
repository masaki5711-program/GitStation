//! What a lock at a commit holds, for the screens (plan 16 §10.1-4,
//! §11.5 P4): the "contains unreviewed parts" band on a merge request and
//! on the project's agent settings. Read only; it does not verify the lock
//! — `forge/agent-lock` (forge-checks) does, on the same bytes.

use forge_agent::{Lock, Tier};
use forge_core::{ObjectId, RefName, RepoId};
use forge_errors::{ErrorCode, ForgeError};
use forge_git::browse::RefLookup;

use crate::{bounded, Marketplace};

/// The parts a lock pins, by tier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockTiers {
    /// The commit read.
    pub commit: ObjectId,
    /// Whether the commit has `.gitstation/agent.lock.json`.
    pub has_lock: bool,
    /// The lock parses (`false`: `forge/agent-lock` fails it).
    pub readable: bool,
    /// Every part the lock pins.
    pub parts: usize,
    /// The community (unreviewed) parts, `slug@version`, in lock order.
    pub community: Vec<String>,
}

impl LockTiers {
    /// The tiers of `bytes` (the lock at `commit`; `None`: no lock).
    pub fn of(commit: ObjectId, bytes: Option<&[u8]>) -> Self {
        let Some(bytes) = bytes else {
            return Self {
                commit,
                has_lock: false,
                readable: true,
                parts: 0,
                community: Vec::new(),
            };
        };
        match Lock::parse(bytes) {
            Ok(lock) => Self {
                commit,
                has_lock: true,
                readable: true,
                parts: lock.parts.len(),
                community: lock
                    .parts
                    .iter()
                    .filter(|p| p.tier.as_deref() == Some(Tier::Community.as_str()))
                    .map(|p| format!("{}@{}", p.slug, p.version))
                    .collect(),
            },
            Err(_) => Self {
                commit,
                has_lock: true,
                readable: false,
                parts: 0,
                community: Vec::new(),
            },
        }
    }
}

impl Marketplace {
    /// The lock's tiers at the tip of `branch` (`None`: the branch is
    /// gone). Errors: git (`FG-AGENT-0007 tree_unreadable` for a managed
    /// area that cannot be read whole), within one bound
    /// (`FG-WEB-0002 operation=agent_lock_tiers`).
    pub async fn lock_tiers_at_ref(
        &self,
        repo: RepoId,
        branch: &RefName,
    ) -> Result<Option<LockTiers>, ForgeError> {
        bounded("agent_lock_tiers", async {
            // The browse API's ref list as cached (invalidated by pushes):
            // a screen read never forces a refresh.
            let commit = match self.browse.find_ref(repo, branch).await? {
                RefLookup::Commit(rev) => ObjectId::parse(&rev.commit).map_err(|_| {
                    ForgeError::new(ErrorCode::Internal).with_context("reason", "invalid_commit_id")
                })?,
                RefLookup::Missing | RefLookup::NotACommit => return Ok(None),
            };
            let managed = self.managed_at(repo, &commit).await?;
            Ok(Some(LockTiers::of(commit, managed.lock.as_deref())))
        })
        .await
    }

    /// The lock's tiers at the default branch's tip (`None`: an empty
    /// repository).
    pub async fn lock_tiers_at_tip(&self, repo: RepoId) -> Result<Option<LockTiers>, ForgeError> {
        bounded("agent_lock_tiers", async {
            let tip = match self.default_tip(repo).await {
                Ok((_, tip)) => tip,
                Err(e) if e.code() == ErrorCode::RepositoryPathNotResolved => return Ok(None),
                Err(e) => return Err(e),
            };
            let managed = self.managed_at(repo, &tip).await?;
            Ok(Some(LockTiers::of(tip, managed.lock.as_deref())))
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)] // tests may fail loudly

    use super::*;

    fn commit() -> ObjectId {
        ObjectId::parse(&"a".repeat(40)).expect("id")
    }

    #[test]
    fn the_community_parts_of_a_lock_are_named() {
        let lock = br#"{"schema_version":1,"parts":[
            {"slug":"claude-code-v2","kind":"adapter","version":"1.0.0","digest":"sha256:00","signature":"s","key_id":"1","files":[]},
            {"slug":"@ada/notes","kind":"skill","version":"1.2.0","digest":"sha256:00","signature":"s","key_id":"1","tier":"community","files":[]}
        ]}"#;
        let t = LockTiers::of(commit(), Some(lock));
        assert!(t.has_lock && t.readable);
        assert_eq!(t.parts, 2);
        assert_eq!(t.community, ["@ada/notes@1.2.0"]);
        let none = LockTiers::of(commit(), None);
        assert!(!none.has_lock && none.readable && none.community.is_empty());
        let bad = LockTiers::of(commit(), Some(b"{"));
        assert!(bad.has_lock && !bad.readable && bad.community.is_empty());
    }
}
