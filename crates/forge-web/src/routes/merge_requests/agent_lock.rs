//! The parts the agent lock of a merge request's source branch pins, by
//! tier (plan 16 §10.1-4, §11.5 P4): `GET …/merge-requests/{iid}/agent-lock`
//! (`MergeRequestRead`: as the repository browse API) → `200`. The screen's
//! "未審査の部品を含む — 自動マージされません" band reads `unreviewed`.
//! Read only; `forge/agent-lock` verifies the same lock (signatures,
//! publication) and keeps auto-merge's `agent_config` stop for it.

use axum::http::StatusCode;
use axum::response::Response;
use forge_auth::MergeRequestCtx;
use forge_errors::{ErrorCode, ForgeError};
use serde::Serialize;

use super::approvals::StoredMr;
use super::{repository, respond};
use crate::app::AppState;
use crate::registry::Dispatched;
use crate::routes::agent_parts::marketplace;
use crate::routes::write::{bounded, json};

/// The path after `{iid}` of [`AGENT_LOCK`].
pub const AGENT_LOCK_SUFFIX: &str = "/agent-lock";
/// `GET` the tiers of the source branch's agent lock.
pub const AGENT_LOCK: &str = "/api/v1/projects/{id}/merge-requests/{iid}/agent-lock";
/// `GET …/agent-lock`: the merge request.
pub const AGENT_LOCK_OF: StoredMr = StoredMr(AGENT_LOCK_SUFFIX);

/// The source branch's agent lock, by tier.
#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MergeRequestAgentLockBody {
    #[schema(minimum = 1)]
    pub iid: i64,
    /// The source branch's tip read (`null`: the branch is gone).
    #[schema(required = true)]
    pub head_sha: Option<String>,
    /// The commit has `.gitstation/agent.lock.json`.
    pub has_lock: bool,
    /// The lock parses (`false`: `forge/agent-lock` fails it).
    pub readable: bool,
    /// Every part version the lock pins.
    #[schema(minimum = 0)]
    pub parts: usize,
    /// The community (unreviewed) part versions, `slug@version`.
    pub community_parts: Vec<String>,
    /// The lock holds a community part: auto-merge leaves this merge
    /// request to a person (`forge/risk` keeps `agent_config` a stop).
    pub unreviewed: bool,
    /// The instance forbids community parts now: `forge/agent-lock` fails
    /// such a lock (FG-AGENT-0026).
    pub community_forbidden: bool,
}

/// `GET …/merge-requests/{iid}/agent-lock` → `200`.
pub async fn agent_lock(state: AppState, request: Dispatched<MergeRequestCtx>) -> Response {
    // Owned before the first await: the request (its body) is not `Sync`.
    let repo = repository(&request);
    let w = request.into_write();
    let built = async {
        let iid = w.proof.id().1.ok_or_else(|| {
            ForgeError::new(ErrorCode::Internal).with_context("reason", "proof_without_iid")
        })?;
        let repo = repo?;
        let market = marketplace(&state)?;
        let branch = &w.proof.ctx().merge_request().source_branch;
        let tiers = market.lock_tiers_at_ref(repo.id, branch).await?;
        let policy = bounded(&state, "agent_community_policy", market.community_policy()).await?;
        let body = match tiers {
            Some(t) => MergeRequestAgentLockBody {
                iid,
                head_sha: Some(t.commit.as_str().to_owned()),
                has_lock: t.has_lock,
                readable: t.readable,
                parts: t.parts,
                unreviewed: !t.community.is_empty(),
                community_parts: t.community,
                community_forbidden: policy.forbidden,
            },
            None => MergeRequestAgentLockBody {
                iid,
                head_sha: None,
                has_lock: false,
                readable: true,
                parts: 0,
                community_parts: Vec::new(),
                unreviewed: false,
                community_forbidden: policy.forbidden,
            },
        };
        json(body)
    }
    .await;
    respond(&w.ctx, StatusCode::OK, built)
}
