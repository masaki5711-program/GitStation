//! Annotated tags written without a working tree (plan 16 §11.2 P1, the
//! browser part authoring): `git mktag` with the tag object on standard
//! input — never `git tag`, never a shell. git checks the object with its
//! fsck rules (`object` an existing object of `type`, a well-formed
//! `tagger` line) and writes it; **no ref is written** here: the caller
//! creates `refs/tags/<name>` in its own `update-ref` transaction.
//!
//! - The tag name is the short name of a validated `refs/tags/…`
//!   [`RefName`]; the tagger a validated [`CommitIdentity`] (no newline,
//!   no NUL, no `<` / `>`); the message at most
//!   [`crate::commit::MAX_MESSAGE_BYTES`], without NUL, `\r` or a line
//!   that would be read as a signature (`-----BEGIN`).
//! - The time is the caller's (seconds since the epoch, UTC), so a test can
//!   pin it.

use std::time::Duration;

use forge_core::{ObjectId, RefName, RepoId};
use forge_errors::{ErrorCode, ForgeError};

use crate::command::Git;
use crate::commit::{CommitIdentity, MAX_MESSAGE_BYTES};
use crate::revision::Revision;
use crate::storage::StorageRoot;

/// One annotated tag of a commit.
#[derive(Debug, Clone)]
pub struct NewTag<'a> {
    /// The commit the tag names.
    pub commit: &'a ObjectId,
    /// `refs/tags/<name>`.
    pub name: &'a RefName,
    pub tagger: &'a CommitIdentity,
    pub message: &'a str,
    /// Seconds since the epoch (UTC).
    pub when: i64,
}

fn refused(reason: &'static str) -> ForgeError {
    ForgeError::new(ErrorCode::Internal).with_context("reason", reason)
}

/// The tag object's bytes (module docs), or `FG-SYS-0001` for input the
/// caller should have refused.
pub(crate) fn tag_object(tag: &NewTag<'_>) -> Result<Vec<u8>, ForgeError> {
    let Some(short) = tag.name.as_str().strip_prefix("refs/tags/") else {
        return Err(refused("tag_ref_not_a_tag"));
    };
    if tag.message.len() > MAX_MESSAGE_BYTES {
        return Err(refused("tag_message_too_long").with_context("bytes", tag.message.len()));
    }
    if tag.message.contains(['\0', '\r'])
        || tag.message.lines().any(|l| l.starts_with("-----BEGIN"))
    {
        return Err(refused("tag_message_invalid"));
    }
    if tag.when < 0 {
        return Err(refused("tag_time_invalid"));
    }
    let mut message = tag.message.trim_end_matches('\n').to_owned();
    message.push('\n');
    Ok(format!(
        "object {}\ntype commit\ntag {short}\ntagger {} <{}> {} +0000\n\n{message}",
        tag.commit.as_str(),
        tag.tagger.name(),
        tag.tagger.email(),
        tag.when,
    )
    .into_bytes())
}

impl Git {
    /// Write `tag` as an annotated tag object in repository `id` (module
    /// docs): its object id. `FG-GIT-0003` when git refuses it (e.g. the
    /// commit does not exist), `FG-GIT-0002` on timeout.
    pub async fn make_tag(
        &self,
        storage: &StorageRoot,
        id: RepoId,
        tag: &NewTag<'_>,
        timeout: Duration,
    ) -> Result<ObjectId, ForgeError> {
        let body = tag_object(tag)?;
        let repo = storage.existing(id)?;
        let out = self
            .command("mktag")
            .repo(&repo)
            .stdin(body)
            .timeout(timeout)
            .output()
            .await
            .map_err(|e| e.with_context("repo_id", id.get()))?;
        ObjectId::parse(String::from_utf8_lossy(&out.stdout).trim()).map_err(|_| {
            ForgeError::new(ErrorCode::GitProcessFailed)
                .with_context("subcommand", "mktag")
                .with_context("reason", "unexpected_output")
        })
    }

    /// The parents of the commit `commit` (`git rev-list --parents
    /// --max-count=1 <commit>`, the id validated; replace refs are off for
    /// every forge git). Empty for a root commit.
    pub async fn commit_parents(
        &self,
        storage: &StorageRoot,
        id: RepoId,
        commit: &ObjectId,
        timeout: Duration,
    ) -> Result<Vec<ObjectId>, ForgeError> {
        let repo = storage.existing(id)?;
        let out = self
            .command("rev-list")
            .arg("--parents")
            .arg("--max-count=1")
            .revision(Revision::object_id(commit.as_str())?)
            .repo(&repo)
            .timeout(timeout)
            .output()
            .await
            .map_err(|e| e.with_context("repo_id", id.get()))?;
        let unexpected = || {
            ForgeError::new(ErrorCode::GitProcessFailed)
                .with_context("subcommand", "rev-list")
                .with_context("reason", "unexpected_output")
                .with_context("repo_id", id.get())
        };
        let text = String::from_utf8_lossy(&out.stdout);
        let mut ids = text.split_whitespace();
        if ids.next() != Some(commit.as_str()) {
            return Err(unexpected());
        }
        ids.map(|p| ObjectId::parse(p).map_err(|_| unexpected()))
            .collect()
    }
}

#[cfg(test)]
#[path = "tag_tests.rs"]
mod tests;
