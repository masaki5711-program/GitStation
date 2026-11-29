//! The version job's request of a mergeability check after a version (M3
//! R2, ADR-0024 §1, §3): the head version's bases, then the check unless
//! the stored status already answers the pair (see `mergeability`).

use forge_core::ids::MergeRequestId;
use forge_core::{CheckReason, MergeabilityStatus, ObjectId, RepoId, RequestId};
use forge_db::review::{self, RefsLock};
use forge_db::Db;
use forge_errors::ForgeError;
use forge_git::RefSnapshot;

use crate::mergeability::system;
use crate::versions::VersionRefs;

/// The version job's step 5: the head version's bases, then a
/// mergeability check unless the stored status answers (head, target tip)
/// already — a decision, or a `check_failed` whose reason a rerun would
/// repeat (`CheckReason::is_deterministic`; git or job trouble never
/// answers). The check's seq when one was requested.
///
/// `backstop` (plan 18 S6, the prepare job; `Some(ask)`): the check's job
/// waits behind the prepare job's own run
/// ([`review::request_check_backstop`]). The seq, and whether its merge
/// result gets the pipeline as asked for (always `false` for the job).
/// `known`: the run's ref snapshot (ADR-0037 Amendment 2026-11-29 d),
/// which answers the target's tip when it covers the target branch (the
/// merge request may have been retargeted since: then git is read).
pub(crate) async fn after_version(
    db: &Db,
    refs: &VersionRefs,
    lock: &RefsLock,
    (mr, repo): (MergeRequestId, RepoId),
    (backstop, known): (Option<bool>, Option<&RefSnapshot>),
    request_id: &RequestId,
) -> Result<Option<(i64, bool)>, ForgeError> {
    let Some(now) = review::refresh_target(db, mr).await? else {
        return Ok(None);
    };
    let current = &now.merge_request;
    if current.state != forge_core::MergeRequestState::Open {
        return Ok(None);
    }
    let Some(head) = current
        .head_sha
        .as_deref()
        .map(ObjectId::parse)
        .transpose()?
    else {
        return Ok(None);
    };
    let tip = refs
        .branch_tip_known(repo, &current.target_branch, lock.deadline(), known)
        .await?;
    if let Some(tip) = &tip {
        let versions = review::list_versions(db, mr).await?;
        let unrecorded = versions
            .iter()
            .find(|v| v.head_sha == head)
            .filter(|v| v.base_sha.is_none() && v.merge_base_sha.is_none());
        if let Some(version) = unrecorded {
            let merge_base = refs.merge_base(repo, tip, &head, lock.deadline()).await?;
            review::record_version_bases(
                db,
                &system(request_id),
                mr,
                version.version_no,
                tip,
                merge_base.as_ref(),
            )
            .await?;
        }
    }
    let stored = review::mergeability_written(db, mr).await?;
    let answered = stored.is_some_and(|s| {
        let answers = match s.status {
            MergeabilityStatus::CanBeMerged | MergeabilityStatus::CannotBeMerged => true,
            MergeabilityStatus::CheckFailed => s.reason.is_some_and(CheckReason::is_deterministic),
            MergeabilityStatus::Unchecked | MergeabilityStatus::Checking => false,
        };
        answers && s.checked_head_sha.as_ref() == Some(&head) && s.checked_target_sha == tip
    });
    if answered {
        return Ok(None);
    }
    let origin = request_id.clone(); // clone: the job keeps its origin
    match backstop {
        None => Ok(review::request_check(db, mr, origin)
            .await?
            .map(|seq| (seq, false))),
        Some(ask) => {
            Ok(
                review::request_check_backstop(db, mr, origin, ask, review::BACKSTOP_DELAY)
                    .await?
                    .map(|c| (c.check_seq, c.asked)),
            )
        }
    }
}
