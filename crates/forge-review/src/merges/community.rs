//! The community-part policy at merge time (plan 16 §11.5 P4, ADR-0032
//! Amendment 2026-12-08 P4; security review HIGH). `forge/agent-lock`
//! reads the policy when it runs on a pushed head, so a head that went
//! green while community parts were allowed would stay green after an
//! administrator forbids them. The request, the merge job and the merge
//! queue's train step therefore read the policy again and, while it
//! forbids, the head's `.gitstation/agent.lock.json`: one community
//! (unreviewed) part refuses the merge with `FG-AGENT-0026 reason=lock`.
//! While forbidden, a lock that cannot be read whole is refused too (the
//! gate cannot tell; `forge/agent-lock` fails it anyway). Allowed (the
//! default): nothing is read.

use std::time::Duration;

use forge_core::{ObjectId, RepoId};
use forge_db::Db;
use forge_errors::ForgeError;
use forge_git::review_inputs::CodeownersFile;
use forge_git::{Git, StorageRoot};

/// The most bytes of a lock read here (a lock of the most parts is far
/// smaller).
const MAX_LOCK_BYTES: usize = 4 * 1024 * 1024;

/// The community parts (`slug@version`) of a lock's bytes; `None` when the
/// lock does not parse.
pub(crate) fn community_parts(bytes: &[u8]) -> Option<Vec<String>> {
    let lock = forge_agent::Lock::parse(bytes).ok()?;
    Some(
        lock.parts
            .iter()
            .filter(|p| p.tier.as_deref() == Some(forge_agent::Tier::Community.as_str()))
            .map(|p| format!("{}@{}", p.slug, p.version))
            .collect(),
    )
}

/// `Ok` unless the instance forbids community parts and `head`'s lock
/// pins one (or cannot be read whole): then `FG-AGENT-0026 reason=lock`
/// (a refusal: 409). Git and the database fail as themselves. Boxed: the
/// merge job's and the queue's futures are deep already (their callers
/// overflowed the test threads' stacks without it).
pub(crate) fn refuse_forbidden_community<'a>(
    db: &'a Db,
    git: (&'a Git, &'a StorageRoot),
    repo: RepoId,
    head: &'a ObjectId,
    timeout: Duration,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), ForgeError>> + Send + 'a>> {
    Box::pin(refuse_inner(db, git, repo, head, timeout))
}

async fn refuse_inner(
    db: &Db,
    (git, storage): (&Git, &StorageRoot),
    repo: RepoId,
    head: &ObjectId,
    timeout: Duration,
) -> Result<(), ForgeError> {
    if !forge_db::agent_policy::community_policy(db)
        .await?
        .forbidden
    {
        return Ok(());
    }
    let refused = |detail: &'static str| {
        forge_db::agent_policy::community_disabled("lock")
            .with_context("detail", detail)
            .with_context("head", head.as_str().to_owned())
    };
    let read = git
        .file_at(
            storage,
            repo,
            head,
            forge_agent::LOCK_PATH,
            MAX_LOCK_BYTES,
            timeout,
        )
        .await?;
    let bytes = match read {
        CodeownersFile::Absent => return Ok(()),
        CodeownersFile::Found { bytes, .. } => bytes,
        CodeownersFile::TooLarge { .. } => return Err(refused("lock_too_large")),
        CodeownersFile::NotAFile { .. } => return Err(refused("lock_not_a_file")),
    };
    match community_parts(&bytes) {
        None => Err(refused("lock_unreadable")),
        Some(parts) if parts.is_empty() => Ok(()),
        Some(parts) => Err(refused("community_part").with_context("parts", parts.join(","))),
    }
}

#[cfg(test)]
mod tests {
    use super::community_parts;

    #[test]
    fn only_community_tiers_are_named() {
        let lock = br#"{"schema_version":1,"parts":[
            {"slug":"claude-code-v2","kind":"adapter","version":"1.0.0","digest":"sha256:00","signature":"s","key_id":"1","files":[]},
            {"slug":"@ada/notes","kind":"skill","version":"1.2.0","digest":"sha256:00","signature":"s","key_id":"1","tier":"community","files":[]}
        ]}"#;
        assert_eq!(
            community_parts(lock),
            Some(vec!["@ada/notes@1.2.0".to_owned()])
        );
        assert_eq!(community_parts(b"{"), None);
    }
}
