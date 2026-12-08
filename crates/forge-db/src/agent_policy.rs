//! The instance's community-part policy (plan 16 §10.1-4, §11.5 P4,
//! migration `20270124100000`): `forge.agent_community_policy_changes`, one
//! append-only row per change an administrator made (audited on
//! `('agent_community_policy', id)`: `agent_community_policy.changed`).
//! The newest row is the policy; no row is the default (allowed).
//!
//! Writers serialize on the advisory lock [`LOCK_KEY`] (exclusive in
//! [`set_community_policy`]); the community publication reads the policy
//! inside its own transaction under the same lock, shared
//! ([`forbidden_locked`]), so a publication that started before the
//! administrator's change either finishes first or sees it.

use forge_core::UserId;
use forge_errors::{ErrorCode, ForgeError};
use serde_json::json;
use sqlx::postgres::PgConnection;

use crate::change::{AuditEntry, ChangeContext, ChangeRecord, ChangeTx, Outcome, Settle};
use crate::{query_error, read_query_error, Db};

/// The audit resource.
pub const RESOURCE: &str = "agent_community_policy";
/// The audit action of a change.
pub const CHANGED: &str = "agent_community_policy.changed";
/// The advisory lock's key text (`hashtextextended(…, 0)`).
const LOCK_KEY: &str = "agent_community_policy";

const TS: &str = "'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'";

/// The policy in effect.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CommunityPolicy {
    /// Community parts are forbidden on the instance.
    pub forbidden: bool,
    /// Who changed it last (`None`: never changed, the default).
    pub changed_by: Option<UserId>,
    /// When (UTC, RFC 3339).
    pub changed_at: Option<String>,
}

type PolicyRow = (bool, i64, Option<String>);

fn of_row(row: Option<PolicyRow>) -> CommunityPolicy {
    row.map_or_else(CommunityPolicy::default, |(forbidden, by, at)| {
        CommunityPolicy {
            forbidden,
            changed_by: Some(UserId::new(by)),
            changed_at: at,
        }
    })
}

fn newest_sql() -> String {
    format!(
        "SELECT forbidden, changed_by, to_char(created_at AT TIME ZONE 'UTC', {TS}) \
         FROM forge.agent_community_policy_changes ORDER BY id DESC LIMIT 1"
    )
}

/// The policy in effect (the read pool).
pub async fn community_policy(db: &Db) -> Result<CommunityPolicy, ForgeError> {
    const QUERY: &str = "agent_policy.community_policy";
    let row: Option<PolicyRow> = db
        .within(QUERY, async {
            sqlx::query_as(&newest_sql())
                .fetch_optional(db.pool().executor())
                .await
                .map_err(|e| read_query_error(QUERY, e))
        })
        .await?;
    Ok(of_row(row))
}

/// Inside a transaction: whether community parts are forbidden, read under
/// the policy's shared advisory lock (held to the end of the transaction).
pub(crate) async fn forbidden_locked(conn: &mut PgConnection) -> Result<bool, ForgeError> {
    const QUERY: &str = "agent_policy.forbidden_locked";
    sqlx::query("SELECT pg_advisory_xact_lock_shared(hashtextextended($1, 0))")
        .bind(LOCK_KEY)
        .execute(&mut *conn)
        .await
        .map_err(|e| query_error(QUERY, e))?;
    let row: Option<bool> = sqlx::query_scalar(
        "SELECT forbidden FROM forge.agent_community_policy_changes ORDER BY id DESC LIMIT 1",
    )
    .fetch_optional(&mut *conn)
    .await
    .map_err(|e| query_error(QUERY, e))?;
    Ok(row.unwrap_or(false))
}

/// The refusal of a community part while the policy forbids them.
pub fn community_disabled(reason: &'static str) -> ForgeError {
    ForgeError::new(ErrorCode::CommunityPartsDisabled).with_context("reason", reason)
}

/// Set the policy to `forbidden` as `caller` (decided by the route:
/// `AgentCommunityPolicySet`). One row and one
/// `agent_community_policy.changed` audit row when it changes; `false`
/// and nothing written when it already was.
pub async fn set_community_policy(
    db: &Db,
    ctx: &ChangeContext,
    caller: UserId,
    forbidden: bool,
) -> Result<(bool, CommunityPolicy), ForgeError> {
    let mut tx = ChangeTx::begin(db, ctx).await?;
    let outcome = async {
        let current: Option<PolicyRow> = tx
            .step(|c| async move {
                sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
                    .bind(LOCK_KEY)
                    .execute(&mut *c)
                    .await
                    .map_err(|e| query_error("agent_policy.set.lock", e))?;
                sqlx::query_as(&newest_sql())
                    .fetch_optional(&mut *c)
                    .await
                    .map_err(|e| query_error("agent_policy.set.read", e))
            })
            .await?;
        let current = of_row(current);
        if current.forbidden == forbidden {
            return Ok(Settle::Discard((false, current)));
        }
        let row: (i64, Option<String>) = tx
            .step(|c| async move {
                sqlx::query_as(&format!(
                    "INSERT INTO forge.agent_community_policy_changes (forbidden, changed_by) \
                     VALUES ($1, $2) RETURNING id, to_char(created_at AT TIME ZONE 'UTC', {TS})"
                ))
                .bind(forbidden)
                .bind(caller.get())
                .fetch_one(c)
                .await
                .map_err(|e| query_error("agent_policy.set.insert", e))
            })
            .await?;
        let (id, at) = row;
        let record = ChangeRecord {
            audit: AuditEntry {
                action: CHANGED,
                outcome: Outcome::Succeeded,
                resource_type: RESOURCE,
                resource_id: Some(id),
                project_id: None,
                error_code: None,
                details: json!({ "forbidden": forbidden, "previous": current.forbidden }),
            },
            affected: Vec::new(),
            events: Vec::new(),
        };
        Ok(Settle::Commit(
            record,
            (
                true,
                CommunityPolicy {
                    forbidden,
                    changed_by: Some(caller),
                    changed_at: at,
                },
            ),
        ))
    }
    .await;
    tx.settle(CHANGED, outcome).await
}

/// How many published (not revoked) community part versions exist: the
/// doctor's `agent.community_policy` line (the read pool).
pub async fn published_community_versions(db: &Db) -> Result<i64, ForgeError> {
    const QUERY: &str = "agent_policy.published_community_versions";
    db.within(QUERY, async {
        sqlx::query_scalar(
            "SELECT count(*) FROM forge.agent_part_versions v \
             JOIN forge.agent_parts p ON p.id = v.part_id \
             WHERE p.tier = 'community' AND v.state = 'published'",
        )
        .fetch_one(db.pool().executor())
        .await
        .map_err(|e| read_query_error(QUERY, e))
    })
    .await
}

#[cfg(test)]
#[path = "agent_policy_tests.rs"]
mod tests;
