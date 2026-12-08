//! A person's agent models (plan 16 §10.2, §11.3 P2, migration
//! `20270123100000`): `forge.agent_models` (a name; only `archived_at`
//! changes, once) and `forge.agent_model_versions` (append-only, each a
//! fully pinned selection and the project-less lock's digest). Both are
//! audited on `('agent_model', id)`: `agent_model.created` (the model and
//! its first version), `agent_model.version_saved`, `agent_model.archived`.
//!
//! Who may read or change a model is decided by forge-auth on its owner
//! (`AgentModelCtx`, loaded with [`owner_of`]); every other read and write
//! also filters by the owner, so a caller that forgot cannot reach another
//! person's model.
//!
//! A person has at most [`MAX_MODELS`] models, archived ones included (a
//! model is never deleted): one more is `FG-AGENT-0025`, and the list
//! returns them all.
//!
//! A new version is a compare-and-swap on the newest version the caller
//! saw ([`save_version`]): another save first is `FG-AGENT-0023`
//! (`stale`, or `raced` on the unique key), and so is an archived model
//! (`archived`; the database guard refuses it too).

use forge_core::UserId;
use forge_errors::{ErrorCode, ForgeError};
use serde_json::json;

use crate::change::{AuditEntry, ChangeContext, ChangeRecord, ChangeTx, Outcome, Settle};
use crate::{query_error, read_query_error, Db};

/// The audit resource of both tables.
pub const RESOURCE: &str = "agent_model";
/// Most models one person has, archived ones included (`FG-AGENT-0025`).
pub const MAX_MODELS: i64 = 200;
/// Most models one person lists: all of them (the cap), so none is dropped.
pub const MAX_LISTED: i64 = MAX_MODELS;
/// Most versions one read lists.
pub const MAX_VERSIONS_LISTED: i64 = 1000;
/// The unique key two saves of the same version race on.
const ONE_VERSION: &str = "agent_model_versions_one_version";

const TS: &str = "'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'";

/// One version to save.
#[derive(Debug, Clone, Copy)]
pub struct NewModelVersion<'a> {
    /// The builder's input as given (an object).
    pub source: &'a serde_json::Value,
    /// The pinned parts (an array of 1..=200).
    pub selection: &'a serde_json::Value,
    /// `sha256:<hex>` of the project-less build's lock.
    pub lock_digest: &'a str,
    /// The selection pins a community (unreviewed) part: the save reads
    /// the instance's policy under its shared lock (plan 16 §11.5 P4), so
    /// it never races an administrator's forbid (`FG-AGENT-0026
    /// reason=build`).
    pub community: bool,
}

/// `FG-AGENT-0026 reason=build` when `version` pins a community part and
/// the policy (read under its shared lock, in `tx`) forbids them.
async fn refuse_forbidden(
    tx: &mut ChangeTx,
    version: &NewModelVersion<'_>,
) -> Result<(), ForgeError> {
    if version.community && tx.step(crate::agent_policy::forbidden_locked).await? {
        return Err(crate::agent_policy::community_disabled("build"));
    }
    Ok(())
}

/// A model's row.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct StoredModel {
    pub id: i64,
    pub owner_user_id: i64,
    pub name: String,
    /// UTC, RFC 3339.
    pub created_at: String,
    pub archived_at: Option<String>,
    /// The newest version (0: none, which a saved model never is).
    pub latest_version: i32,
    pub latest_lock_digest: Option<String>,
    pub latest_saved_at: Option<String>,
}

/// One saved version.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct StoredModelVersion {
    pub model_id: i64,
    pub version: i32,
    pub source: serde_json::Value,
    pub selection: serde_json::Value,
    pub lock_digest: String,
    /// UTC, RFC 3339.
    pub created_at: String,
}

fn model_sql(filter: &str) -> String {
    format!(
        "SELECT m.id, m.owner_user_id, m.name, \
         to_char(m.created_at AT TIME ZONE 'UTC', {TS}) AS created_at, \
         to_char(m.archived_at AT TIME ZONE 'UTC', {TS}) AS archived_at, \
         coalesce(l.version, 0) AS latest_version, l.lock_digest AS latest_lock_digest, \
         to_char(l.created_at AT TIME ZONE 'UTC', {TS}) AS latest_saved_at \
         FROM forge.agent_models AS m \
         LEFT JOIN LATERAL (SELECT v.version, v.lock_digest, v.created_at \
             FROM forge.agent_model_versions AS v WHERE v.model_id = m.id \
             ORDER BY v.version DESC LIMIT 1) AS l ON true \
         WHERE {filter}"
    )
}

fn version_sql(filter: &str) -> String {
    format!(
        "SELECT v.model_id, v.version, v.source, v.selection, v.lock_digest, \
         to_char(v.created_at AT TIME ZONE 'UTC', {TS}) AS created_at \
         FROM forge.agent_model_versions AS v WHERE {filter}"
    )
}

/// A model name: 1..=100 characters, no control character (the table's
/// check, said first with a reason): `FG-WEB-0006`-shaped by the route.
pub fn valid_name(name: &str) -> bool {
    let n = name.chars().count();
    (1..=100).contains(&n) && !name.chars().any(char::is_control) && name.trim() == name
}

fn conflict(reason: &'static str, model: i64) -> ForgeError {
    ForgeError::new(ErrorCode::AgentModelVersionConflict)
        .with_context("reason", reason)
        .with_context("model_id", model)
}

fn not_found(model: i64) -> ForgeError {
    ForgeError::new(ErrorCode::NotFound)
        .with_context("resource", RESOURCE)
        .with_context("model_id", model)
}

fn entry(action: &'static str, model: i64, details: serde_json::Value) -> ChangeRecord {
    ChangeRecord {
        audit: AuditEntry {
            action,
            outcome: Outcome::Succeeded,
            resource_type: RESOURCE,
            resource_id: Some(model),
            project_id: None,
            error_code: None,
            details,
        },
        affected: Vec::new(),
        events: Vec::new(),
    }
}

fn is_unique_violation(e: &sqlx::Error, constraint: &str) -> bool {
    e.as_database_error()
        .is_some_and(|d| d.code().as_deref() == Some("23505") && d.constraint() == Some(constraint))
}

/// Create `owner`'s model `name` with its first version: one
/// `agent_model.created` audit row. Returns the model's id.
pub async fn create(
    db: &Db,
    ctx: &ChangeContext,
    owner: UserId,
    name: &str,
    first: &NewModelVersion<'_>,
) -> Result<i64, ForgeError> {
    let mut tx = ChangeTx::begin(db, ctx).await?;
    let outcome = async {
        refuse_forbidden(&mut tx, first).await?;
        // Counted under the owner's lock: two creates cannot both pass.
        let count: i64 = tx
            .step(|c| async move {
                sqlx::query(
                    "SELECT pg_advisory_xact_lock(hashtextextended('agent_model_owner:' || $1::text, 0))",
                )
                .bind(owner.get())
                .execute(&mut *c)
                .await
                .map_err(|e| query_error("agent_models.create.lock", e))?;
                sqlx::query_scalar("SELECT count(*) FROM forge.agent_models WHERE owner_user_id = $1")
                    .bind(owner.get())
                    .fetch_one(&mut *c)
                    .await
                    .map_err(|e| query_error("agent_models.create.count", e))
            })
            .await?;
        if count >= MAX_MODELS {
            return Err(ForgeError::new(ErrorCode::AgentModelLimitReached)
                .with_context("reason", "models")
                .with_context("count", count)
                .with_context("limit", MAX_MODELS)
                .with_context("user_id", owner.get()));
        }
        let id: i64 = tx
            .step(|c| async move {
                sqlx::query_scalar(
                    "INSERT INTO forge.agent_models (owner_user_id, name) VALUES ($1, $2) \
                     RETURNING id",
                )
                .bind(owner.get())
                .bind(name)
                .fetch_one(c)
                .await
                .map_err(|e| query_error("agent_models.create.model", e))
            })
            .await?;
        insert_version(&mut tx, id, 1, first).await?;
        let details = json!({
            "model_id": id, "name": name, "version": 1, "lock_digest": first.lock_digest,
        });
        Ok(Settle::Commit(
            entry("agent_model.created", id, details),
            id,
        ))
    }
    .await;
    tx.settle("agent_model.created", outcome).await
}

async fn insert_version(
    tx: &mut ChangeTx,
    model: i64,
    version: i32,
    v: &NewModelVersion<'_>,
) -> Result<(), ForgeError> {
    tx.step(|c| async move {
        sqlx::query(
            "INSERT INTO forge.agent_model_versions (model_id, version, source, selection, \
             lock_digest) VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(model)
        .bind(version)
        .bind(v.source)
        .bind(v.selection)
        .bind(v.lock_digest)
        .execute(c)
        .await
        .map_err(|e| {
            if is_unique_violation(&e, ONE_VERSION) {
                conflict("raced", model)
            } else {
                query_error("agent_models.version.insert", e)
            }
        })
    })
    .await
    .map(|_| ())
}

/// Save the next version of `owner`'s model `model` when its newest
/// version is still `expected` (module docs): one
/// `agent_model.version_saved` audit row; the new version number.
/// `FG-REPO-0005` for a model that is not the owner's (or none).
pub async fn save_version(
    db: &Db,
    ctx: &ChangeContext,
    owner: UserId,
    model: i64,
    expected: i32,
    next: &NewModelVersion<'_>,
) -> Result<i32, ForgeError> {
    let mut tx = ChangeTx::begin(db, ctx).await?;
    let outcome = async {
        refuse_forbidden(&mut tx, next).await?;
        // The model's row: an archive cannot slip in between.
        let row: Option<bool> = tx
            .step(|c| async move {
                sqlx::query_scalar(
                    "SELECT archived_at IS NOT NULL FROM forge.agent_models \
                     WHERE id = $1 AND owner_user_id = $2 FOR SHARE",
                )
                .bind(model)
                .bind(owner.get())
                .fetch_optional(c)
                .await
                .map_err(|e| query_error("agent_models.save.model", e))
            })
            .await?;
        match row {
            None => return Err(not_found(model)),
            Some(true) => return Err(conflict("archived", model)),
            Some(false) => {}
        }
        let latest: i32 = tx
            .step(|c| async move {
                sqlx::query_scalar(
                    "SELECT coalesce(max(version), 0) FROM forge.agent_model_versions \
                     WHERE model_id = $1",
                )
                .bind(model)
                .fetch_one(c)
                .await
                .map_err(|e| query_error("agent_models.save.latest", e))
            })
            .await?;
        if latest != expected {
            return Err(conflict("stale", model)
                .with_context("expected", expected)
                .with_context("latest", latest));
        }
        let version = latest
            .checked_add(1)
            .ok_or_else(|| conflict("stale", model))?;
        insert_version(&mut tx, model, version, next).await?;
        let details = json!({
            "model_id": model, "version": version, "lock_digest": next.lock_digest,
        });
        Ok(Settle::Commit(
            entry("agent_model.version_saved", model, details),
            version,
        ))
    }
    .await;
    tx.settle("agent_model.version_saved", outcome).await
}

/// Archive `owner`'s model `model` (set once): `true` when this call
/// archived it, `false` when it already was (nothing written).
pub async fn archive(
    db: &Db,
    ctx: &ChangeContext,
    owner: UserId,
    model: i64,
) -> Result<bool, ForgeError> {
    let mut tx = ChangeTx::begin(db, ctx).await?;
    let outcome = async {
        let row: Option<bool> = tx
            .step(|c| async move {
                sqlx::query_scalar(
                    "SELECT archived_at IS NOT NULL FROM forge.agent_models \
                     WHERE id = $1 AND owner_user_id = $2 FOR UPDATE",
                )
                .bind(model)
                .bind(owner.get())
                .fetch_optional(c)
                .await
                .map_err(|e| query_error("agent_models.archive.model", e))
            })
            .await?;
        match row {
            None => Err(not_found(model)),
            Some(true) => Ok(Settle::Discard(false)),
            Some(false) => {
                tx.step(|c| async move {
                    sqlx::query("UPDATE forge.agent_models SET archived_at = now() WHERE id = $1")
                        .bind(model)
                        .execute(c)
                        .await
                        .map_err(|e| query_error("agent_models.archive.update", e))
                })
                .await?;
                Ok(Settle::Commit(
                    entry("agent_model.archived", model, json!({ "model_id": model })),
                    true,
                ))
            }
        }
    }
    .await;
    tx.settle("agent_model.archived", outcome).await
}

/// The owner of `model` (`None`: no such model): what forge-auth decides
/// on (`AgentModelCtx`). The one read not filtered by an owner.
pub async fn owner_of(db: &Db, model: i64) -> Result<Option<UserId>, ForgeError> {
    const QUERY: &str = "agent_models.owner_of";
    let owner: Option<i64> = db
        .within(QUERY, async {
            sqlx::query_scalar("SELECT owner_user_id FROM forge.agent_models WHERE id = $1")
                .bind(model)
                .fetch_optional(db.pool().executor())
                .await
                .map_err(|e| read_query_error(QUERY, e))
        })
        .await?;
    Ok(owner.map(UserId::new))
}

/// `owner`'s model `model` with its newest version (`None`: no such model
/// of `owner`).
pub async fn model(db: &Db, owner: UserId, model: i64) -> Result<Option<StoredModel>, ForgeError> {
    const QUERY: &str = "agent_models.model";
    db.within(QUERY, async {
        sqlx::query_as(&model_sql("m.id = $1 AND m.owner_user_id = $2"))
            .bind(model)
            .bind(owner.get())
            .fetch_optional(db.pool().executor())
            .await
            .map_err(|e| read_query_error(QUERY, e))
    })
    .await
}

/// `owner`'s models, newest first, at most [`MAX_LISTED`]; archived ones
/// only with `archived`.
pub async fn list(db: &Db, owner: UserId, archived: bool) -> Result<Vec<StoredModel>, ForgeError> {
    const QUERY: &str = "agent_models.list";
    db.within(QUERY, async {
        sqlx::query_as(&model_sql(
            "m.owner_user_id = $1 AND ($2 OR m.archived_at IS NULL) ORDER BY m.id DESC LIMIT $3",
        ))
        .bind(owner.get())
        .bind(archived)
        .bind(MAX_LISTED)
        .fetch_all(db.pool().executor())
        .await
        .map_err(|e| read_query_error(QUERY, e))
    })
    .await
}

/// The versions of `owner`'s model `model`, newest first, at most
/// [`MAX_VERSIONS_LISTED`] (empty: no such model of `owner`).
pub async fn versions(
    db: &Db,
    owner: UserId,
    model: i64,
) -> Result<Vec<StoredModelVersion>, ForgeError> {
    const QUERY: &str = "agent_models.versions";
    db.within(QUERY, async {
        sqlx::query_as(&version_sql(
            "v.model_id = $1 AND EXISTS (SELECT 1 FROM forge.agent_models AS m \
             WHERE m.id = v.model_id AND m.owner_user_id = $3) \
             ORDER BY v.version DESC LIMIT $2",
        ))
        .bind(model)
        .bind(MAX_VERSIONS_LISTED)
        .bind(owner.get())
        .fetch_all(db.pool().executor())
        .await
        .map_err(|e| read_query_error(QUERY, e))
    })
    .await
}

/// Version `version` of `owner`'s model `model` (`None`: no such version
/// of a model of `owner`).
pub async fn version(
    db: &Db,
    owner: UserId,
    model: i64,
    version: i32,
) -> Result<Option<StoredModelVersion>, ForgeError> {
    const QUERY: &str = "agent_models.version";
    db.within(QUERY, async {
        sqlx::query_as(&version_sql(
            "v.model_id = $1 AND v.version = $2 AND EXISTS (SELECT 1 FROM forge.agent_models \
             AS m WHERE m.id = v.model_id AND m.owner_user_id = $3)",
        ))
        .bind(model)
        .bind(version)
        .bind(owner.get())
        .fetch_optional(db.pool().executor())
        .await
        .map_err(|e| read_query_error(QUERY, e))
    })
    .await
}

#[cfg(test)]
#[path = "agent_models_tests.rs"]
mod tests;
