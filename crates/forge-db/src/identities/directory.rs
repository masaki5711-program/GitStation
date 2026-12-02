//! The PFS portal's members before they sign in (ADR-0021 amendment
//! 2026-12-02): the worker task `directory_sync` hands every person the
//! portal's user management grants GitStation to [`provision`], which
//! applies **the sign-in's own link-or-create step** to each of them:
//!
//! 1. `(issuer, sub)` is linked → that user. A listed, enabled person's
//!    display name follows the portal's (`user.display_name_synced`, an
//!    active human only); nothing else is changed.
//! 2. not linked and `enabled = false` → nothing (counted as
//!    `not_enabled`): a person the portal switched off is never created.
//! 3. otherwise `login_steps` under [`LinkRules::EmployeeNumberOnly`]
//!    (the configuration requires `claims_source = access_token`), which
//!    here **only creates**: a person whose employee number any user
//!    already has is skipped (`existing_user_signs_in_first`; they link at
//!    their own first sign-in through the signed token), and otherwise a
//!    new human named by the employee number is created — never an
//!    administrator. The audit rows are the sign-in's (`user.created`,
//!    `user.identity_linked`) with `via = directory`; `last_login_at`
//!    stays NULL and the identity is `directory_unverified`: the first
//!    sign-in (and the portal's widget lookup) trusts it only when the
//!    verified token's employee number is the user's, and the sign-in then
//!    confirms it (`user.identity_verified`, taking the token's e-mail).
//! 4. two listed people with one employee number → both skipped
//!    (`staff_id_duplicate`).
//!
//! One worker at a time: the run holds a session advisory lock on a
//! detached connection (`provision` answers `None` when it is held).
//!
//! A refusal (`FG-AUTH-0014` with its `reason`; also `account_disabled` /
//! `not_human` for an existing account the sign-in would refuse) skips
//! that person and is counted per reason — the run goes on. Any other
//! failure (the database) ends the run with its code; what was already
//! written stays (each person is one change). Nothing is ever disabled or
//! deleted here: a person who left the list, or was switched off, keeps
//! their account until the operator offboards them (the sign-in already
//! refuses them without the access role).
//!
//! The run's result is kept in `forge.directory_sync_state` (one row,
//! counts only) for `forge doctor` ([`record_success`], [`record_failure`],
//! [`health`]).

use std::collections::{BTreeMap, HashMap, HashSet};

use forge_core::ids::UserId;
use forge_core::{AuditDetails, UserKind};
use forge_errors::{ErrorCode, ForgeError};

use super::{
    conflict, fits, login_steps, LinkOrigin, LinkPolicy, LinkRules, LoginAccount, LoginIdentity,
    LoginOutcome, MAX_DISPLAY_NAME, RESOURCE,
};
use crate::change::{ChangeContext, ChangeRecord, ChangeTx, Settle};
use crate::{query_error, read_query_error, Db};

/// One person of the portal's list, as the identity-api states them.
/// Personal data: never logged, never audited.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryPerson {
    /// The Keycloak subject (`sub` of the person's tokens).
    pub subject: String,
    /// The portal's login name (informational: a new user is named by the
    /// employee number, as at the sign-in).
    pub username: String,
    pub display_name: String,
    pub email: Option<String>,
    /// The employee number (`staff_id`).
    pub staff_id: Option<String>,
    pub enabled: bool,
}

/// What one [`provision`] did (counts only).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Provisioned {
    /// People listed.
    pub members: u32,
    pub created: u32,
    pub linked: u32,
    pub renamed: u32,
    /// Linked already, nothing to change.
    pub unchanged: u32,
    /// Listed with `enabled = false` (never created, never touched).
    pub not_enabled: u32,
    /// Refused by the link rules, per `reason`.
    pub skipped: BTreeMap<String, u32>,
}

impl Provisioned {
    pub fn skipped_total(&self) -> u32 {
        self.skipped.values().sum()
    }

    /// Whether the run wrote anything.
    pub fn touched(&self) -> bool {
        self.created + self.linked + self.renamed > 0
    }

    /// The skip reasons as `reason:count` pairs (for the log; no person).
    pub fn skipped_reasons(&self) -> String {
        self.skipped
            .iter()
            .map(|(r, n)| format!("{r}:{n}"))
            .collect::<Vec<_>>()
            .join(",")
    }
}

/// The display name a user gets from the portal (as the sign-in's `name`):
/// trimmed, without control characters, at most 255 characters; `None`
/// when nothing is left.
fn display_name_of(raw: &str) -> Option<String> {
    let name: String = raw
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_DISPLAY_NAME)
        .collect();
    let name = name.trim().to_owned();
    (!name.is_empty()).then_some(name)
}

/// The account the directory may link to or create: the sign-in's
/// admission without its access-role half (the portal's list is that
/// grant). A disabled account or a bot is not linked.
fn admit(account: LoginAccount) -> Result<(), ForgeError> {
    match account {
        LoginAccount::New | LoginAccount::Active => Ok(()),
        LoginAccount::Disabled => Err(conflict("account_disabled")),
        LoginAccount::NotHuman => Err(conflict("not_human")),
    }
}

/// A linked identity's user as the directory sees it.
struct Linked {
    user: UserId,
    kind: String,
    state: String,
    display_name: String,
}

/// The subjects asked for in one query of [`linked_of`].
const LINKED_CHUNK: usize = 1_000;

/// The listed people's linked users, read in chunks of the listed subjects
/// (bounded by the list, never the whole table).
async fn linked_of(
    db: &Db,
    issuer: &str,
    people: &[DirectoryPerson],
) -> Result<HashMap<String, Linked>, ForgeError> {
    let subjects: Vec<String> = people.iter().map(|p| p.subject.clone()).collect(); // clone: bound
    let mut linked = HashMap::with_capacity(subjects.len());
    for chunk in subjects.chunks(LINKED_CHUNK) {
        let rows: Vec<(String, i64, String, String, String)> = db
            .within("identities.directory.linked", async {
                // The subject is not readable on the read pool (tables.toml).
                let mut conn = db
                    .write_pool()
                    .acquire()
                    .await
                    .map_err(|e| query_error("identities.directory.linked.acquire", e))?;
                sqlx::query_as(
                    "SELECT i.subject, u.id, u.kind, u.state, u.display_name \
                     FROM forge.user_identities i JOIN forge.users u ON u.id = i.user_id \
                     WHERE i.issuer = $1 AND i.subject = ANY($2)",
                )
                .bind(issuer)
                .bind(chunk)
                .fetch_all(&mut *conn)
                .await
                .map_err(|e| query_error("identities.directory.linked", e))
            })
            .await?;
        for (subject, id, kind, state, display_name) in rows {
            linked.insert(
                subject,
                Linked {
                    user: UserId::new(id),
                    kind,
                    state,
                    display_name,
                },
            );
        }
    }
    Ok(linked)
}

/// The advisory lock key of the sync (one worker at a time).
const SYNC_LOCK: &str = "forge.directory_sync";

/// Take the sync's session-level advisory lock on a connection detached
/// from the pool: `None` when another worker holds it. Dropping the
/// connection closes the session and so releases the lock on every path
/// (a cancelled run too); a pooled connection could keep it.
async fn try_lock(db: &Db) -> Result<Option<sqlx::PgConnection>, ForgeError> {
    db.within("identities.directory.lock", async {
        let mut conn = db
            .write_pool()
            .acquire()
            .await
            .map_err(|e| query_error("identities.directory.lock.acquire", e))?
            .detach();
        let taken: bool =
            sqlx::query_scalar("SELECT pg_catalog.pg_try_advisory_lock(hashtextextended($1, 0))")
                .bind(SYNC_LOCK)
                .fetch_one(&mut conn)
                .await
                .map_err(|e| query_error("identities.directory.lock", e))?;
        Ok(taken.then_some(conn))
    })
    .await
}

/// The upper-cased employee numbers listed more than once.
fn duplicated_staff_ids(people: &[DirectoryPerson]) -> HashSet<String> {
    let mut seen: HashMap<String, u32> = HashMap::new();
    for p in people {
        if let Some(s) = p
            .staff_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            *seen.entry(s.to_ascii_uppercase()).or_insert(0) += 1;
        }
    }
    seen.into_iter()
        .filter(|(_, n)| *n > 1)
        .map(|(s, _)| s)
        .collect()
}

/// One person's display name, as one audited change; `false` when another
/// change got there first (nothing written).
async fn rename(
    db: &Db,
    ctx: &ChangeContext,
    user: UserId,
    name: &str,
) -> Result<bool, ForgeError> {
    let mut tx = ChangeTx::begin(db, ctx).await?;
    let outcome = async {
        let changed = tx
            .step(|c| async move {
                sqlx::query(
                    "UPDATE forge.users SET display_name = $2, updated_at = now() \
                     WHERE id = $1 AND kind = 'human' AND state = 'active' \
                     AND display_name <> $2",
                )
                .bind(user.get())
                .bind(name)
                .execute(c)
                .await
                .map(|r| r.rows_affected())
                .map_err(|e| query_error("identities.directory.rename", e))
            })
            .await?;
        if changed == 0 {
            return Ok(Settle::Discard(false));
        }
        let record =
            ChangeRecord::audit_only(&AuditDetails::UserDisplayNameSynced, RESOURCE, user.get());
        Ok(Settle::Commit(record, true))
    }
    .await;
    tx.settle("user.display_name_synced", outcome).await
}

/// The sign-in's link-or-create step for one listed person.
async fn link_or_create(
    db: &Db,
    ctx: &ChangeContext,
    issuer: &str,
    person: &DirectoryPerson,
    policy: LinkPolicy,
) -> Result<LoginOutcome, ForgeError> {
    let identity = LoginIdentity {
        issuer,
        subject: &person.subject,
        employee_number: person.staff_id.as_deref(),
        email: person.email.as_deref(),
        // Never used under EmployeeNumberOnly: the e-mail never links.
        email_verified: false,
        preferred_username: Some(&person.username),
        name: Some(&person.display_name),
    };
    let mut tx = ChangeTx::begin(db, ctx).await?;
    let outcome = login_steps(&mut tx, &identity, policy, admit, LinkOrigin::Directory).await;
    tx.settle("user.identity_linked", outcome).await
}

/// Apply the portal's list (see the module documentation) under the
/// sync's advisory lock: `Ok(None)` when another worker is syncing
/// (nothing done). `policy` must be [`LinkRules::EmployeeNumberOnly`]
/// (`FG-SYS-0001 reason=directory_needs_employee_number_rules` otherwise:
/// the configuration refuses it at load). `ctx` is the worker's (`system`).
pub async fn provision(
    db: &Db,
    ctx: &ChangeContext,
    issuer: &str,
    people: &[DirectoryPerson],
    policy: LinkPolicy,
) -> Result<Option<Provisioned>, ForgeError> {
    if !matches!(policy.rules, LinkRules::EmployeeNumberOnly { .. }) {
        return Err(ForgeError::new(ErrorCode::Internal)
            .with_context("reason", "directory_needs_employee_number_rules"));
    }
    let Some(lock) = try_lock(db).await? else {
        return Ok(None);
    };
    let done = provision_locked(db, ctx, issuer, people, policy).await;
    // Closing the session releases the lock.
    drop(lock);
    done.map(Some)
}

async fn provision_locked(
    db: &Db,
    ctx: &ChangeContext,
    issuer: &str,
    people: &[DirectoryPerson],
    policy: LinkPolicy,
) -> Result<Provisioned, ForgeError> {
    if !fits(issuer) {
        return Err(
            ForgeError::new(ErrorCode::Internal).with_context("reason", "identity_out_of_range")
        );
    }
    let linked = linked_of(db, issuer, people).await?;
    let duplicated = duplicated_staff_ids(people);
    let mut done = Provisioned {
        members: u32::try_from(people.len()).unwrap_or(u32::MAX),
        ..Provisioned::default()
    };
    let mut skipped: BTreeMap<String, u32> = BTreeMap::new();
    let mut skip = |reason: String| *skipped.entry(reason).or_insert(0) += 1;
    let mut counts = Counts::default();
    for person in people {
        if !fits(&person.subject) {
            skip("subject_invalid".to_owned());
            continue;
        }
        // One employee number for two listed people: none of them is
        // touched (the portal's data is wrong; never a guess).
        if person
            .staff_id
            .as_deref()
            .is_some_and(|s| duplicated.contains(&s.trim().to_ascii_uppercase()))
        {
            skip("staff_id_duplicate".to_owned());
            continue;
        }
        if let Some(user) = linked.get(&person.subject) {
            if !person.enabled {
                counts.not_enabled += 1;
                continue;
            }
            let wanted = display_name_of(&person.display_name);
            let active_human = user.kind == UserKind::Human.as_str() && user.state == "active";
            match wanted {
                Some(name) if active_human && name != user.display_name => {
                    if rename(db, ctx, user.user, &name).await? {
                        counts.renamed += 1;
                    } else {
                        counts.unchanged += 1;
                    }
                }
                _ => counts.unchanged += 1,
            }
            continue;
        }
        if !person.enabled {
            counts.not_enabled += 1;
            continue;
        }
        match link_or_create(db, ctx, issuer, person, policy).await {
            Ok(LoginOutcome::Created { .. }) => counts.created += 1,
            Ok(LoginOutcome::Linked { .. }) => counts.linked += 1,
            Ok(LoginOutcome::Existing { .. }) => counts.unchanged += 1,
            Err(e) if e.code() == ErrorCode::IdentityLinkConflict => {
                let reason = e
                    .context()
                    .iter()
                    .find(|(k, _)| *k == "reason")
                    .map_or_else(|| "unknown".to_owned(), |(_, v)| v.clone()); // clone: counted
                skip(reason);
            }
            Err(e) => return Err(e),
        }
    }
    done.created = counts.created;
    done.linked = counts.linked;
    done.renamed = counts.renamed;
    done.unchanged = counts.unchanged;
    done.not_enabled = counts.not_enabled;
    done.skipped = skipped;
    Ok(done)
}

#[derive(Default)]
struct Counts {
    created: u32,
    linked: u32,
    renamed: u32,
    unchanged: u32,
    not_enabled: u32,
}

// ------------------------------------------------------------------ state

fn count(n: u32) -> i32 {
    i32::try_from(n).unwrap_or(i32::MAX)
}

/// Record a successful run (`failures = 0`, the counts).
pub async fn record_success(db: &Db, done: &Provisioned) -> Result<(), ForgeError> {
    db.within("identities.directory.record_success", async {
        let mut conn = db
            .write_pool()
            .acquire()
            .await
            .map_err(|e| query_error("identities.directory.record_success.acquire", e))?;
        sqlx::query(
            "INSERT INTO forge.directory_sync_state AS s (id, last_attempt_at, last_success_at, \
             failures, last_error_code, last_reason, members, created_users, linked_users, \
             renamed_users, skipped, not_enabled) \
             VALUES (true, now(), now(), 0, NULL, NULL, $1, $2, $3, $4, $5, $6) \
             ON CONFLICT (id) DO UPDATE SET last_attempt_at = now(), last_success_at = now(), \
             failures = 0, last_error_code = NULL, last_reason = NULL, members = $1, \
             created_users = $2, linked_users = $3, renamed_users = $4, skipped = $5, \
             not_enabled = $6",
        )
        .bind(count(done.members))
        .bind(count(done.created))
        .bind(count(done.linked))
        .bind(count(done.renamed))
        .bind(count(done.skipped_total()))
        .bind(count(done.not_enabled))
        .execute(&mut *conn)
        .await
        .map(|_| ())
        .map_err(|e| query_error("identities.directory.record_success", e))
    })
    .await
}

/// A reason the state row's CHECK accepts (`[a-z][a-z0-9_]{0,39}`), or
/// `other`.
fn stored_reason(reason: &str) -> &str {
    let ok = (1..=40).contains(&reason.len())
        && reason.as_bytes()[0].is_ascii_lowercase()
        && reason
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    if ok {
        reason
    } else {
        "other"
    }
}

/// Record a failed run (`failures + 1`, the code and reason); the counts
/// and `last_success_at` of the last success stay.
pub async fn record_failure(db: &Db, code: ErrorCode, reason: &str) -> Result<(), ForgeError> {
    let reason = stored_reason(reason);
    db.within("identities.directory.record_failure", async {
        let mut conn = db
            .write_pool()
            .acquire()
            .await
            .map_err(|e| query_error("identities.directory.record_failure.acquire", e))?;
        sqlx::query(
            "INSERT INTO forge.directory_sync_state AS s (id, last_attempt_at, failures, \
             last_error_code, last_reason) VALUES (true, now(), 1, $1, $2) \
             ON CONFLICT (id) DO UPDATE SET last_attempt_at = now(), \
             failures = LEAST(s.failures, 2147483646) + 1, last_error_code = $1, \
             last_reason = $2",
        )
        .bind(code.id())
        .bind(reason)
        .execute(&mut *conn)
        .await
        .map(|_| ())
        .map_err(|e| query_error("identities.directory.record_failure", e))
    })
    .await
}

/// doctor's view of the last runs (the read pool).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryHealth {
    /// Seconds since the last successful run (`None`: never).
    pub success_age_secs: Option<i64>,
    pub failures: i32,
    pub last_error_code: Option<String>,
    pub last_reason: Option<String>,
    pub members: i32,
    pub skipped: i32,
    pub not_enabled: i32,
}

/// The state row (`None`: the task never ran).
pub async fn health(db: &Db) -> Result<Option<DirectoryHealth>, ForgeError> {
    type Row = (
        Option<i64>,
        i32,
        Option<String>,
        Option<String>,
        i32,
        i32,
        i32,
    );
    let row: Option<Row> = db
        .within("identities.directory.health", async {
            let mut conn = db.acquire().await?;
            sqlx::query_as(
                "SELECT extract(epoch FROM now() - last_success_at)::bigint, failures, \
                 last_error_code, last_reason, members, skipped, not_enabled \
                 FROM forge.directory_sync_state WHERE id",
            )
            .fetch_optional(&mut *conn)
            .await
            .map_err(|e| read_query_error("identities.directory.health", e))
        })
        .await?;
    Ok(row.map(
        |(
            success_age_secs,
            failures,
            last_error_code,
            last_reason,
            members,
            skipped,
            not_enabled,
        )| {
            DirectoryHealth {
                success_age_secs,
                failures,
                last_error_code,
                last_reason,
                members,
                skipped,
                not_enabled,
            }
        },
    ))
}

#[cfg(test)]
#[path = "directory_tests.rs"]
mod tests;
