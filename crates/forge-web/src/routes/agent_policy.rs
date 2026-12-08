//! The instance's community-part policy (plan 16 §10.1-4, §11.5 P4,
//! ADR-0032 Amendment 2026-12-08 P4; `forge_db::agent_policy`):
//!
//! - `GET /api/v1/agent-community-policy` (`AgentCommunityPolicyRead`:
//!   every signed-in account, `read_api`): whether community (unreviewed)
//!   parts are forbidden, who changed it last and when, and how many
//!   community versions are published (the impact the administrator's
//!   confirmation shows).
//! - `PUT /api/v1/admin/agent-community-policy` `{"forbidden": bool}`
//!   (`AgentCommunityPolicySet`: an administrator, a person, a web session
//!   only) → `200` the same body and `changed`. Audited
//!   (`agent_community_policy.changed`) when it changes.
//!
//! While forbidden: publishing a community part, and building, saving or
//! applying with one, is `409 FG-AGENT-0026`; `forge/agent-lock` fails a
//! lock that pins one.

use axum::http::StatusCode;
use axum::response::Response;
use forge_auth::InstanceCtx;
use forge_errors::ForgeError;
use serde::{Deserialize, Serialize};

use crate::app::AppState;
use crate::registry::Dispatched;
use crate::routes::agent_parts::{marketplace, request_of, respond};
use crate::routes::write::{bounded, json};

/// `GET` the policy.
pub const POLICY: &str = "/api/v1/agent-community-policy";
/// `PUT` the policy (administrators).
pub const ADMIN_POLICY: &str = "/api/v1/admin/agent-community-policy";
/// One boolean.
pub const MAX_BODY: usize = 256;

pub use crate::routes::runners::OnInstance;

/// `PUT /api/v1/admin/agent-community-policy`.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PutCommunityPolicy {
    /// Forbid community (unreviewed) parts on the whole instance.
    pub forbidden: bool,
}

/// Who changed the policy last, and when.
#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PolicyChangeBody {
    /// The administrator's user id — shown to administrators only
    /// (`null` for everyone else).
    #[schema(required = true, minimum = 1)]
    pub by: Option<i64>,
    /// UTC, RFC 3339.
    #[schema(required = true)]
    pub at: Option<String>,
}

/// The instance's community-part policy.
#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CommunityPolicyBody {
    /// Community parts are forbidden: publishing, building, saving and
    /// applying with one is FG-AGENT-0026, and `forge/agent-lock` fails a
    /// lock that pins one.
    pub forbidden: bool,
    /// The last change (`null`: never changed — allowed, the default).
    #[schema(required = true)]
    pub changed: Option<PolicyChangeBody>,
    /// Community part versions published and not revoked now.
    #[schema(minimum = 0)]
    pub published_community_versions: i64,
    /// This request changed it (`PUT` only; `false` on `GET`).
    pub updated: bool,
}

fn body(
    policy: &forge_marketplace::CommunityPolicy,
    count: i64,
    updated: bool,
    admin: bool,
) -> CommunityPolicyBody {
    CommunityPolicyBody {
        forbidden: policy.forbidden,
        changed: policy.changed_by.map(|by| PolicyChangeBody {
            // Who changed it is the administrators' to see (review LOW).
            by: admin.then(|| by.get()),
            at: policy.changed_at.clone(), // clone: the answer owns it
        }),
        published_community_versions: count,
        updated,
    }
}

async fn count(state: &AppState) -> Result<i64, ForgeError> {
    bounded(
        state,
        "agent_community_policy_count",
        marketplace(state)?.published_community_versions(),
    )
    .await
}

/// `GET /api/v1/agent-community-policy` → `200`.
pub async fn read(state: AppState, request: Dispatched<InstanceCtx>) -> Response {
    let w = request.into_write();
    let built = async {
        let policy = bounded(
            &state,
            "agent_community_policy",
            marketplace(&state)?.community_policy(),
        )
        .await?;
        let admin = w.proof.principal().admin_rights();
        json(body(&policy, count(&state).await?, false, admin))
    }
    .await;
    respond(&w.ctx, StatusCode::OK, built)
}

/// `PUT /api/v1/admin/agent-community-policy` → `200`.
pub async fn put(
    state: AppState,
    request: Dispatched<InstanceCtx, PutCommunityPolicy>,
) -> Response {
    let w = request.into_write();
    let built = async {
        let (changed, policy) = marketplace(&state)?
            .set_community_policy(&request_of(&w), &w.proof, w.input.forbidden)
            .await?;
        let admin = w.proof.principal().admin_rights();
        json(body(&policy, count(&state).await?, changed, admin))
    }
    .await;
    respond(&w.ctx, StatusCode::OK, built)
}
