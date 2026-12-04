//! `tokens::authenticate`: resolve a presented token on the write pool (the
//! read pool cannot see hashes, ADR-0018), compare in constant time, and
//! record `last_used_at` at most every 10 minutes without an audit row.

use std::net::IpAddr;
use std::time::Duration;

use forge_core::ids::UserId;
use forge_core::token::{self, TokenSecret};
use forge_core::{AdminSource, RequestId};
use forge_errors::{ErrorCode, ForgeError};
use sqlx::PgConnection;

use super::{parse_scopes, TokenIdentity};
use crate::change::{Actor, ChangeContext};
use crate::{query_error, Db};

/// Compared against when the public id is unknown, so a miss costs the
/// same hash and comparison as a hit (no timing signal for existence).
const DUMMY_HASH: [u8; 32] = [0u8; 32];

/// After the replacement's first use retires a rotated token, the old
/// token is refused as an ordinary revoked token for this long (requests
/// already in flight from the same PC); only after it is a reuse that
/// revokes the PC (ADR-0044 §5).
pub const REUSE_GRACE: Duration = Duration::from_secs(60);

/// The token and its owner, as one statement reads them.
#[derive(sqlx::FromRow)]
struct Row {
    id: i64,
    user_id: i64,
    secret_sha256: Vec<u8>,
    scopes: Vec<String>,
    is_agent: bool,
    revoked: bool,
    expired: bool,
    is_admin: bool,
    /// `users.admin_source`: a token carries only a flag the CLI manages
    /// (`AdminSource::standing_admin`; an administrator granted by the
    /// identity provider's role is re-checked only at sign-ins and refresh
    /// checks, which a token never passes — ADR-0021 amendment 2026-11-24).
    admin_source: String,
    active: bool,
    stale: bool,
    username: String,
    display_name: String,
    kind: String,
    /// Plan 24 P1 (ADR-0044 §3): this token replaced one that is still
    /// live — its first use retires that one.
    replaced_live: bool,
    /// The token's PC (`None`: an ordinary token).
    device_id: Option<i64>,
    /// ADR-0044 §5 reuse detection: this token was retired by its
    /// replacement's first use more than [`REUSE_GRACE`] ago, and its PC is
    /// still connected.
    reused: bool,
}

fn rejected(reason: &'static str) -> ForgeError {
    ForgeError::new(ErrorCode::Unauthenticated).with_context("reason", reason)
}

/// Resolve a presented token string.
///
/// `FG-AUTH-0001` (reason in the context, never in the user message):
/// `malformed`, `unknown`, `mismatch`, `revoked`, `expired` — checked in
/// that order, so the state of a token is told only to its secret's holder.
/// A valid token of a disabled owner is `FG-AUTH-0004`
/// (`reason=owner_disabled`) here, so no caller can forget that check, and
/// its use is not recorded.
/// `FG-DB-0001` when the database cannot be used (never a 401);
/// `FG-DB-0019` for a stored row this build cannot read. Updates
/// `last_used_at` at most every 10 minutes, unaudited; a failure of that
/// update is logged once (`FG-DB-0002`, warn) and authentication proceeds.
pub async fn authenticate(
    db: &Db,
    request_id: &RequestId,
    presented: &str,
) -> Result<TokenIdentity, ForgeError> {
    authenticate_from(db, request_id, presented, None).await
}

/// [`authenticate`] with the request's source address (recorded on the
/// reuse detection's revocation, ADR-0044 §5).
pub async fn authenticate_from(
    db: &Db,
    request_id: &RequestId,
    presented: &str,
    source_ip: Option<IpAddr>,
) -> Result<TokenIdentity, ForgeError> {
    let plain = token::parse(presented).map_err(|_| rejected("malformed"))?;
    let public_id = plain.public_id().as_str();
    db.within("tokens.authenticate", async {
        let mut conn = db
            .write_pool()
            .acquire()
            .await
            .map_err(|e| query_error("tokens.authenticate.acquire", e))?;
        let row: Option<Row> = sqlx::query_as(
            "SELECT t.id, t.user_id, t.secret_sha256, t.scopes, t.is_agent, \
             t.revoked_at IS NOT NULL AS revoked, t.expires_at <= now() AS expired, \
             u.is_admin, u.admin_source, \
             u.state = 'active' AS active, \
             (t.last_used_at IS NULL OR t.last_used_at < now() - interval '10 minutes') AS stale, \
             u.username, u.display_name, u.kind, \
             (t.replaces_token_id IS NOT NULL AND EXISTS (SELECT 1 FROM forge.tokens o \
               WHERE o.id = t.replaces_token_id AND o.revoked_at IS NULL)) AS replaced_live, \
             t.device_id, \
             (t.revoked_reason IS NOT DISTINCT FROM 'rotated' \
              AND t.revoked_at <= now() - make_interval(secs => $2) \
              AND EXISTS (SELECT 1 FROM forge.devices d \
                WHERE d.id = t.device_id AND d.revoked_at IS NULL)) AS reused \
             FROM forge.tokens t JOIN forge.users u ON u.id = t.user_id \
             WHERE t.public_id = $1",
        )
        .bind(public_id)
        .bind(REUSE_GRACE.as_secs_f64())
        .fetch_optional(&mut *conn)
        .await
        .map_err(|e| query_error("tokens.authenticate.lookup", e))?;
        let Some(Row {
            id,
            user_id,
            secret_sha256: hash,
            scopes,
            is_agent,
            revoked,
            expired,
            is_admin,
            admin_source,
            active,
            stale,
            username,
            display_name,
            kind,
            replaced_live,
            device_id,
            reused,
        }) = row
        else {
            // Equal work for a miss; black_box keeps the comparison from
            // being optimised away, since its result is deliberately unused.
            std::hint::black_box(token::verify(&DUMMY_HASH, plain.secret()));
            return Err(rejected("unknown"));
        };
        let matched = matches_hash(id, &hash, plain.secret())
            .map_err(|e| e.with_context("public_id", public_id))?;
        if !matched {
            return Err(rejected("mismatch").with_context("public_id", public_id));
        }
        if revoked {
            if let (true, Some(device_id)) = (reused, device_id) {
                // The holder of a rotated-out token is not the PC that uses
                // its replacement: the whole PC goes (ADR-0044 §5).
                drop(conn);
                let mut ctx = ChangeContext::new(Actor::System, request_id.clone()); // clone: the same request
                ctx.source_ip = source_ip;
                return Err(crate::devices::revoke_for_reuse(
                    db,
                    &ctx,
                    crate::devices::Reuse {
                        reason: "rotated_token_used",
                        token_id: id,
                        device_id,
                        user: UserId::new(user_id),
                    },
                )
                .await
                .with_context("public_id", public_id));
            }
            return Err(rejected("revoked").with_context("public_id", public_id));
        }
        if expired {
            return Err(rejected("expired").with_context("public_id", public_id));
        }
        if !active {
            return Err(ForgeError::new(ErrorCode::AccountDisabled)
                .with_context("reason", "owner_disabled")
                .with_context("user", user_id)
                .with_context("public_id", public_id));
        }
        let scopes = parse_scopes(id, public_id, &scopes)?;
        let kind = crate::users::parse_kind(user_id, &kind)?;
        let source = AdminSource::parse(&admin_source).ok_or_else(|| {
            ForgeError::new(ErrorCode::CredentialDataInvalid)
                .with_context("reason", "unknown_admin_source")
                .with_context("user", user_id)
                .with_context("token_id", id)
                .with_context("public_id", public_id)
        })?;
        let is_admin = AdminSource::standing_admin(is_admin, source);
        if stale {
            touch(&mut conn, request_id, id).await;
        }
        drop(conn);
        if replaced_live {
            // The replacement's first use retires the token it replaced
            // (ADR-0044 §3). Losing that only leaves it to the 24-hour
            // sweep, so a failure is logged once here and the request
            // proceeds; it is never silent.
            if let Err(e) =
                crate::devices::retire_replaced(db, request_id, id, UserId::new(user_id)).await
            {
                tracing::warn!(
                    target: "forge_db",
                    request_id = %request_id,
                    error_code = e.code().id(),
                    token_id = id,
                    error = %e,
                    "retiring the replaced token failed; the sweep retires it later"
                );
            }
        }
        Ok(TokenIdentity {
            token_id: id,
            user_id: UserId::new(user_id),
            username,
            display_name,
            is_admin,
            scopes,
            is_agent,
            kind,
        })
    })
    .await
}

/// The HTTP layer's authenticator (`forge serve` injects the `Db` as
/// `forge_web::AppState.authenticator`, like the readiness probe): exactly
/// [`authenticate`].
impl forge_core::Authenticator for Db {
    fn authenticate<'a>(
        &'a self,
        request_id: &'a RequestId,
        presented: &'a str,
    ) -> forge_core::authenticator::AuthFuture<'a> {
        Box::pin(authenticate(self, request_id, presented))
    }

    fn authenticate_from<'a>(
        &'a self,
        request_id: &'a RequestId,
        presented: &'a str,
        source_ip: Option<IpAddr>,
    ) -> forge_core::authenticator::AuthFuture<'a> {
        Box::pin(authenticate_from(self, request_id, presented, source_ip))
    }

    /// M4 C3: a runner's or a job's token (`crate::ci_runners`).
    fn authenticate_ci<'a>(
        &'a self,
        request_id: &'a RequestId,
        presented: &'a str,
    ) -> forge_core::CiAuthFuture<'a> {
        crate::ci_runners::authenticate_ci(self, request_id, presented)
    }

    /// M4 C13: an SSH key by its fingerprint (`crate::ssh_keys`).
    fn authenticate_ssh_key<'a>(
        &'a self,
        request_id: &'a RequestId,
        fingerprint: &'a str,
        record_use: bool,
    ) -> forge_core::SshKeyAuthFuture<'a> {
        Box::pin(crate::ssh_keys::authenticate(
            self,
            request_id,
            fingerprint,
            record_use,
        ))
    }
}

/// Constant-time comparison with the stored hash; a hash that is not 32
/// bytes is `FG-DB-0019 reason=bad_hash` (the CHECK was bypassed).
fn matches_hash(token_id: i64, stored: &[u8], secret: &TokenSecret) -> Result<bool, ForgeError> {
    let stored: [u8; 32] = stored.try_into().map_err(|_| {
        ForgeError::new(ErrorCode::CredentialDataInvalid)
            .with_context("reason", "bad_hash")
            .with_context("token_id", token_id)
    })?;
    Ok(token::verify(&stored, secret))
}

/// Record the use. Losing it only makes `last_used_at` older, so a failure
/// is logged once here (the boundary of this side effect) and the request
/// proceeds; it is never silent.
async fn touch(conn: &mut PgConnection, request_id: &RequestId, token_id: i64) {
    // Plan 24 P1: a device token also marks its PC as seen (unaudited).
    let result = sqlx::query(
        "WITH t AS (UPDATE forge.tokens SET last_used_at = now() WHERE id = $1 \
         AND (last_used_at IS NULL OR last_used_at < now() - interval '10 minutes') \
         RETURNING device_id) \
         UPDATE forge.devices d SET last_seen_at = now() FROM t WHERE d.id = t.device_id",
    )
    .bind(token_id)
    .execute(conn)
    .await;
    if let Err(e) = result {
        let e = query_error("tokens.authenticate.touch", e);
        tracing::warn!(
            target: "forge_db",
            request_id = %request_id,
            error_code = e.code().id(),
            token_id,
            error = %e,
            "recording the token's last use failed; authentication proceeds"
        );
    }
}
