//! Connected PCs and their device authorizations (plan 24 P1, ADR-0044,
//! ADR-0019 Amendment 2026-12-04).
//!
//! The primary flow is the browser loopback:
//!
//! - [`approve_loopback`]: the person, signed in (Keycloak SSO), presses
//!   「接続する」; a one-time code bound to gstn's PKCE challenge and its
//!   127.0.0.1 / [::1] port, 5 minutes;
//! - [`exchange`]: gstn presents the code, the verifier and the port once
//!   and receives the device and its two tokens.
//!
//! The device code flow is the fallback without a local browser (SSH):
//!
//! - [`start`]: a PC (anonymous) starts an authorization: the device code
//!   (only its SHA-256 stored) and the user code, 10 minutes.
//! - [`pending`] / [`decide`]: the person, in a browser session, sees the
//!   PC's name, address and code and approves or denies it.
//! - [`poll`]: the PC asks with its device code every 5 seconds
//!   (`slow_down` when faster); an approved authorization is consumed once:
//!   the device and its two tokens (gstn / git and Claude Code) are created
//!   in that one change.
//! - [`rotate`]: a device token with fewer than 14 days left receives its
//!   replacement (same device, scopes, is_agent and name). The replaced
//!   token is retired when the replacement is first used
//!   ([`retire_replaced`], called by `tokens::authenticate`) or by
//!   [`sweep_replaced`] 24 hours after the rotation.
//! - [`list`] / [`revoke`]: the owner's PCs; revoking one revokes its tokens.
//!
//! Lock order (no cycles with `tokens::issue`, `users::disable` and each
//! other): authorization row → owner (`users`) → device → token.

use std::net::IpAddr;
use std::time::Duration;

use forge_core::device_code::{self, AuthCode, DeviceCode, LoopbackHost, UserCode};
use forge_core::ids::UserId;
use forge_core::{AuditDetails, RequestId, Scope, UserKind};
use forge_errors::{ErrorCode, ForgeError};
use serde_json::json;

use crate::change::{Actor, AuditEntry, ChangeContext, ChangeRecord, ChangeTx, Outcome};
use crate::tokens::{self, DeviceTokenRow, Issued, MAX_ACTIVE_TOKENS};
use crate::{query_error, read_query_error, Db};

/// How long a started device code authorization may be approved and polled.
pub const AUTHORIZATION_LIFETIME: Duration = Duration::from_secs(10 * 60);
/// How long a loopback code may be exchanged.
pub const LOOPBACK_LIFETIME: Duration = Duration::from_secs(5 * 60);
/// The polling interval; a faster poll is answered `slow_down`.
pub const POLL_INTERVAL: Duration = Duration::from_secs(5);
/// The lifetime of a device token (and of each replacement).
pub const DEVICE_TOKEN_EXPIRY: Duration = Duration::from_secs(90 * 24 * 3600);
/// A device token may be replaced when fewer than this is left.
pub const ROTATION_WINDOW: Duration = Duration::from_secs(14 * 24 * 3600);
/// A replaced token is retired at the latest this long after the rotation.
pub const REPLACED_GRACE: Duration = Duration::from_secs(24 * 3600);
/// The scopes of both device tokens (ADR-0044 §2).
pub const DEVICE_SCOPES: &[Scope] = &[Scope::ReadRepository, Scope::WriteRepository, Scope::Api];
/// The longest PC name, in characters (the token names add a prefix and
/// stay within 100).
pub const MAX_CLIENT_NAME_CHARS: usize = 80;
/// Wrong loopback exchanges (verifier, host or port) before the code is
/// marked expired.
pub const MAX_EXCHANGE_FAILURES: i16 = 3;
/// The rows one sweep run handles at most.
pub const SWEEP_BATCH: i64 = 100;
/// The worker's audit label for the reuse detection's revocation.
const REUSE_ACTOR_LABEL: &str = "forge-reuse-detection";
/// The tokens one connection creates.
const TOKENS_PER_DEVICE: i64 = 2;
/// User codes drawn before giving up on a collision with a pending one.
const USER_CODE_ATTEMPTS: usize = 3;

/// The audit resource of an authorization (tables.toml `audit_resource`).
const AUTHZ_RESOURCE: &str = "device_authorization";
/// The audit resource of devices and tokens: the owner.
const USER_RESOURCE: &str = "user";

fn invalid(reason: &'static str) -> ForgeError {
    ForgeError::new(ErrorCode::DeviceCodeInvalid).with_context("reason", reason)
}

fn rotation_refused(reason: &'static str, token_id: i64) -> ForgeError {
    ForgeError::new(ErrorCode::DeviceTokenRotationRefused)
        .with_context("reason", reason)
        .with_context("token_id", token_id)
}

fn owner_refused(reason: &'static str, user: i64) -> ForgeError {
    ForgeError::new(ErrorCode::TokenRequestInvalid)
        .with_context("reason", reason)
        .with_context("user", user)
}

fn not_found(resource: &'static str) -> ForgeError {
    ForgeError::new(ErrorCode::NotFound)
        .with_context("resource", resource)
        .with_context("reason", "absent")
}

fn rng_error(e: forge_core::token::TokenError) -> ForgeError {
    ForgeError::new(ErrorCode::Internal)
        .with_context("reason", "rng_unavailable")
        .with_context("source", format!("{e:?}"))
}

fn entry(
    action: &'static str,
    resource_type: &'static str,
    resource_id: i64,
    details: serde_json::Value,
) -> AuditEntry {
    AuditEntry {
        action,
        outcome: Outcome::Succeeded,
        resource_type,
        resource_id: Some(resource_id),
        project_id: None,
        error_code: None,
        details,
    }
}

fn only(audit: AuditEntry) -> ChangeRecord {
    ChangeRecord {
        audit,
        affected: Vec::new(),
        events: Vec::new(),
    }
}

/// The audit row of a `token.*` change on the owner (the details' own
/// action and JSON).
fn token_entry(details: &AuditDetails, user: UserId) -> AuditEntry {
    entry(
        details.action(),
        USER_RESOURCE,
        user.get(),
        details.to_value(),
    )
}

fn secs(d: Duration) -> i64 {
    // Every constant here is far below i64::MAX seconds.
    i64::try_from(d.as_secs()).unwrap_or(i64::MAX)
}

/// A PC name: 1..=80 characters, no control or invisible format character
/// (it becomes part of the token names and is shown on the approval page).
fn validate_client_name(name: &str) -> Result<(), ForgeError> {
    let len = name.chars().count();
    if len == 0 || len > MAX_CLIENT_NAME_CHARS {
        return Err(invalid("client_name").with_context("len", len));
    }
    if name
        .chars()
        .any(|c| c.is_control() || tokens::is_invisible_format(c))
    {
        return Err(invalid("client_name").with_context("detail", "control_character"));
    }
    Ok(())
}

// ── start ────────────────────────────────────────────────────────────────

/// What [`start`] gives the PC. `device_code` is the only place its value
/// exists.
#[derive(Debug)]
pub struct Started {
    pub authorization_id: i64,
    pub device_code: DeviceCode,
    pub user_code: UserCode,
    pub expires_in: Duration,
    pub interval: Duration,
}

/// Start an authorization for the PC `client_name` (the request's address,
/// `ctx.source_ip`, is kept as `requested_ip`): one
/// `device_authorization.started` audit row (actor usually anonymous).
/// A bad name is `FG-AUTH-0033 reason=client_name`, nothing written.
pub async fn start(db: &Db, ctx: &ChangeContext, client_name: &str) -> Result<Started, ForgeError> {
    validate_client_name(client_name)?;
    let device_code = device_code::generate_device_code().map_err(rng_error)?;
    let hash = device_code.sha256();
    let ip = ctx.source_ip.map(|ip| ip.to_string());
    let lifetime = secs(AUTHORIZATION_LIFETIME);
    for _ in 0..USER_CODE_ATTEMPTS {
        let user_code = device_code::generate_user_code().map_err(rng_error)?;
        let mut tx = ChangeTx::begin(db, ctx).await?;
        let (code, ip) = (user_code.as_str(), ip.as_deref());
        let request = ctx.request_id.as_str();
        let id: Option<i64> = tx
            .step(|c| async move {
                sqlx::query_scalar(
                    "INSERT INTO forge.device_authorizations (kind, device_code_hash, user_code, \
                     client_name, requested_ip, expires_at, created_request_id) \
                     VALUES ('device_code', $1, $2, $3, $4::inet, \
                     now() + make_interval(secs => $5), $6) \
                     ON CONFLICT (user_code) WHERE state = 'pending' DO NOTHING RETURNING id",
                )
                .bind(hash.as_slice())
                .bind(code)
                .bind(client_name)
                .bind(ip)
                .bind(lifetime as f64)
                .bind(request)
                .fetch_optional(c)
                .await
                .map_err(|e| query_error("devices.start.insert", e))
            })
            .await?;
        let Some(id) = id else {
            tx.rollback("device_authorization.started").await;
            continue;
        };
        tx.commit(only(entry(
            "device_authorization.started",
            AUTHZ_RESOURCE,
            id,
            json!({ "authorization_id": id }),
        )))
        .await?
        .require_recorded("device_authorization.started")?;
        return Ok(Started {
            authorization_id: id,
            device_code,
            user_code,
            expires_in: AUTHORIZATION_LIFETIME,
            interval: POLL_INTERVAL,
        });
    }
    Err(ForgeError::new(ErrorCode::Internal)
        .with_context("reason", "user_code_collisions")
        .with_context("attempts", USER_CODE_ATTEMPTS))
}

// ── the person's decision ────────────────────────────────────────────────

/// A pending authorization as the approval page shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingAuthorization {
    pub authorization_id: i64,
    pub client_name: String,
    /// The address the PC started from (`None`: unknown).
    pub requested_ip: Option<String>,
    /// RFC 3339, UTC.
    pub created_at: String,
    pub expires_at: String,
}

/// The pending, unexpired authorization `code` names (`None`: none). On
/// the write pool: the read pool never sees user codes.
pub async fn pending(db: &Db, code: &UserCode) -> Result<Option<PendingAuthorization>, ForgeError> {
    type Row = (i64, String, Option<String>, String, String);
    let row: Option<Row> = db
        .within("devices.pending", async {
            let mut conn = db
                .write_pool()
                .acquire()
                .await
                .map_err(|e| query_error("devices.pending.acquire", e))?;
            sqlx::query_as(
                "SELECT id, client_name, host(requested_ip), \
                 to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
                 to_char(expires_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
                 FROM forge.device_authorizations \
                 WHERE user_code = $1 AND state = 'pending' AND expires_at > now()",
            )
            .bind(code.as_str())
            .fetch_optional(&mut *conn)
            .await
            .map_err(|e| query_error("devices.pending", e))
        })
        .await?;
    Ok(row.map(
        |(authorization_id, client_name, requested_ip, created_at, expires_at)| {
            PendingAuthorization {
                authorization_id,
                client_name,
                requested_ip,
                created_at,
                expires_at,
            }
        },
    ))
}

/// The person's answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Approve; refused when the browser's address is not the PC's or
    /// either is unknown (`FG-AUTH-0036`): the person must confirm
    /// (ADR-0044 §9).
    Approve,
    /// Approve, the person having confirmed that the PC is elsewhere (the
    /// second confirmation after `FG-AUTH-0036`).
    ApproveOtherAddress,
    Deny,
}

impl Decision {
    fn approves(self) -> bool {
        matches!(self, Decision::Approve | Decision::ApproveOtherAddress)
    }
}

/// What [`decide`] wrote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Decided {
    pub authorization_id: i64,
    /// The approver's address differs from the PC's, or either is unknown
    /// (approved only with the explicit second confirmation; never a
    /// refusal: NAT, VPN and proxies differ for one PC too).
    pub ip_mismatch: bool,
}

/// Approve or deny the pending authorization `code` names, as `approver`
/// (the signed-in person, `ctx.source_ip` their address): one
/// `device_authorization.approved` / `.denied` audit row. No token is
/// created here; the PC receives its tokens from [`poll`].
///
/// Errors: `FG-AUTH-0002 reason=session_required` when `ctx` carries a
/// token (approval is a session's, ADR-0044 §1; `authorize()` decides it
/// first, this is the backstop); `FG-AUTH-0033 reason=unknown_user_code`
/// (no pending authorization has the code) or `reason=expired` (it is
/// marked expired); `FG-AUTH-0036 reason=address_mismatch` for
/// [`Decision::Approve`] from another address than the PC's, or
/// `reason=address_unknown` when either address is unknown (nothing
/// written); `FG-AUTH-0008 reason=owner_not_human` /
/// `owner_disabled` for an approval by an account that may not hold device
/// tokens.
pub async fn decide(
    db: &Db,
    ctx: &ChangeContext,
    approver: UserId,
    code: &UserCode,
    decision: Decision,
) -> Result<Decided, ForgeError> {
    if ctx.credential_id.is_some() {
        return Err(ForgeError::new(ErrorCode::InsufficientScope)
            .with_context("reason", "session_required")
            .with_context("action", "device_authorization.decide"));
    }
    let mut tx = ChangeTx::begin(db, ctx).await?;
    let code_str = code.as_str();
    let row: Option<(i64, Option<String>, bool)> = tx
        .step(|c| async move {
            sqlx::query_as(
                "SELECT id, host(requested_ip), expires_at <= now() \
                 FROM forge.device_authorizations \
                 WHERE user_code = $1 AND state = 'pending' FOR UPDATE",
            )
            .bind(code_str)
            .fetch_optional(c)
            .await
            .map_err(|e| query_error("devices.decide.lock", e))
        })
        .await?;
    let Some((id, requested_ip, expired)) = row else {
        tx.rollback("device_authorization.decided").await;
        return Err(invalid("unknown_user_code"));
    };
    if expired {
        expire_on(&mut tx, id).await?;
        tx.commit(expired_record(id))
            .await?
            .require_recorded("device_authorization.expired")?;
        return Err(invalid("expired").with_context("authorization", id));
    }
    if decision.approves() {
        let owner: Option<(String, String)> = tx
            .step(|c| async move {
                sqlx::query_as("SELECT kind, state FROM forge.users WHERE id = $1 FOR SHARE")
                    .bind(approver.get())
                    .fetch_optional(c)
                    .await
                    .map_err(|e| query_error("devices.decide.owner", e))
            })
            .await?;
        let Some((kind, state)) = owner else {
            return Err(not_found("user"));
        };
        if kind != UserKind::Human.as_str() {
            return Err(owner_refused("owner_not_human", approver.get()));
        }
        if state != "active" {
            return Err(owner_refused("owner_disabled", approver.get()));
        }
    }
    let approver_ip = ctx.source_ip.map(|ip| ip.to_string());
    // Only two known, equal addresses count as "the same place": an
    // unknown one (behind a proxy that forwarded nothing usable) needs the
    // second confirmation like a different one.
    let mismatch = match (&requested_ip, &approver_ip) {
        (Some(a), Some(b)) if same_ip(a, b) => None,
        (Some(_), Some(_)) => Some("address_mismatch"),
        _ => Some("address_unknown"),
    };
    let ip_mismatch = mismatch.is_some();
    if let (Some(reason), Decision::Approve) = (mismatch, decision) {
        tx.rollback("device_authorization.approved").await;
        return Err(ForgeError::new(ErrorCode::DeviceApprovalNeedsConfirmation)
            .with_context("reason", reason)
            .with_context("authorization", id));
    }
    let (state, approved_by, action) = match decision {
        Decision::Approve | Decision::ApproveOtherAddress => (
            "approved",
            Some(approver.get()),
            "device_authorization.approved",
        ),
        Decision::Deny => ("denied", None, "device_authorization.denied"),
    };
    let ip = match decision {
        Decision::Approve | Decision::ApproveOtherAddress => approver_ip.as_deref(),
        Decision::Deny => None,
    };
    let request = ctx.request_id.as_str();
    tx.step(|c| async move {
        sqlx::query(
            "UPDATE forge.device_authorizations SET state = $2, approved_by = $3, \
             approved_ip = $4::inet, decided_at = now(), decided_request_id = $5 WHERE id = $1",
        )
        .bind(id)
        .bind(state)
        .bind(approved_by)
        .bind(ip)
        .bind(request)
        .execute(c)
        .await
        .map_err(|e| query_error("devices.decide.update", e))
    })
    .await?;
    tx.commit(only(entry(
        action,
        AUTHZ_RESOURCE,
        id,
        json!({
            "authorization_id": id,
            "user_id": approver.get(),
            "ip_mismatch": ip_mismatch,
            "other_address_confirmed": decision == Decision::ApproveOtherAddress,
        }),
    )))
    .await?
    .require_recorded(action)?;
    Ok(Decided {
        authorization_id: id,
        ip_mismatch,
    })
}

/// Two `host()` renderings name the same address (an IPv4 address and its
/// IPv4-mapped IPv6 form count as one).
fn same_ip(a: &str, b: &str) -> bool {
    let canonical = |s: &str| {
        s.parse::<IpAddr>().ok().map(|ip| match ip {
            IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
            v4 => v4,
        })
    };
    match (canonical(a), canonical(b)) {
        (Some(x), Some(y)) => x == y,
        _ => a == b,
    }
}

async fn expire_on(tx: &mut ChangeTx, id: i64) -> Result<(), ForgeError> {
    tx.step(|c| async move {
        sqlx::query("UPDATE forge.device_authorizations SET state = 'expired' WHERE id = $1")
            .bind(id)
            .execute(c)
            .await
            .map_err(|e| query_error("devices.expire", e))
    })
    .await?;
    Ok(())
}

fn expired_record(id: i64) -> ChangeRecord {
    only(entry(
        "device_authorization.expired",
        AUTHZ_RESOURCE,
        id,
        json!({ "authorization_id": id }),
    ))
}

// ── the browser loopback flow (primary) ──────────────────────────────────

/// What gstn put in the `/-/connect` URL (the route checks the shapes too;
/// [`approve_loopback`] refuses a bad one as `FG-AUTH-0033`).
#[derive(Debug, Clone)]
pub struct LoopbackRequest {
    pub client_name: String,
    /// The PC's PKCE S256 challenge.
    pub code_challenge: String,
    pub redirect_host: LoopbackHost,
    pub redirect_port: u16,
}

/// What [`approve_loopback`] gives the browser to redirect with. `code` is
/// the only place its value exists.
#[derive(Debug)]
pub struct LoopbackApproved {
    pub authorization_id: i64,
    pub code: AuthCode,
    pub redirect_host: LoopbackHost,
    pub redirect_port: u16,
    pub expires_in: Duration,
}

/// The person pressed 「接続する」 in their browser session: one `loopback`
/// authorization, written pending and approved in this one change (one
/// `device_authorization.approved` audit row), with a fresh one-time code
/// (only its SHA-256 stored) bound to the challenge and the redirect,
/// valid [`LOOPBACK_LIFETIME`]. The caller redirects to
/// `forge_core::device_code::loopback_redirect` and nowhere else.
///
/// Errors (nothing written): `FG-AUTH-0002 reason=session_required` for a
/// token (the backstop under `authorize()`); `FG-AUTH-0033` with `reason`
/// = `client_name`, `code_challenge`, `redirect_port`; `FG-AUTH-0008
/// reason=owner_not_human` / `owner_disabled`.
pub async fn approve_loopback(
    db: &Db,
    ctx: &ChangeContext,
    approver: UserId,
    request: &LoopbackRequest,
) -> Result<LoopbackApproved, ForgeError> {
    if ctx.credential_id.is_some() {
        return Err(ForgeError::new(ErrorCode::InsufficientScope)
            .with_context("reason", "session_required")
            .with_context("action", "device_authorization.approve_loopback"));
    }
    validate_client_name(&request.client_name)?;
    if !device_code::is_code_challenge(&request.code_challenge) {
        return Err(invalid("code_challenge"));
    }
    if !device_code::is_redirect_port(request.redirect_port) {
        return Err(invalid("redirect_port").with_context("port", request.redirect_port));
    }
    let code = device_code::generate_auth_code().map_err(rng_error)?;
    let hash = code.sha256();
    let mut tx = ChangeTx::begin(db, ctx).await?;
    lock_owner(&mut tx, approver).await?;
    let ip = ctx.source_ip.map(|ip| ip.to_string());
    let (ip, request_id) = (ip.as_deref(), ctx.request_id.as_str());
    let lifetime = secs(LOOPBACK_LIFETIME);
    let id: i64 = tx
        .step(|c| async move {
            sqlx::query_scalar(
                "INSERT INTO forge.device_authorizations (kind, auth_code_hash, code_challenge, \
                 redirect_host, redirect_port, client_name, requested_ip, expires_at, \
                 created_request_id) VALUES ('loopback', $1, $2, $3, $4, $5, $6::inet, \
                 now() + make_interval(secs => $7), $8) RETURNING id",
            )
            .bind(hash.as_slice())
            .bind(request.code_challenge.as_str())
            .bind(request.redirect_host.as_str())
            .bind(i32::from(request.redirect_port))
            .bind(request.client_name.as_str())
            .bind(ip)
            .bind(lifetime as f64)
            .bind(request_id)
            .fetch_one(c)
            .await
            .map_err(|e| query_error("devices.approve_loopback.insert", e))
        })
        .await?;
    tx.step(|c| async move {
        sqlx::query(
            "UPDATE forge.device_authorizations SET state = 'approved', approved_by = $2, \
             approved_ip = $3::inet, decided_at = now(), decided_request_id = $4 WHERE id = $1",
        )
        .bind(id)
        .bind(approver.get())
        .bind(ip)
        .bind(request_id)
        .execute(c)
        .await
        .map_err(|e| query_error("devices.approve_loopback.approve", e))
    })
    .await?;
    tx.commit(only(entry(
        "device_authorization.approved",
        AUTHZ_RESOURCE,
        id,
        json!({
            "authorization_id": id,
            "user_id": approver.get(),
            "kind": "loopback",
            "redirect_port": request.redirect_port,
        }),
    )))
    .await?
    .require_recorded("device_authorization.approved")?;
    Ok(LoopbackApproved {
        authorization_id: id,
        code,
        redirect_host: request.redirect_host,
        redirect_port: request.redirect_port,
        expires_in: LOOPBACK_LIFETIME,
    })
}

/// gstn exchanges the redirected code and its PKCE verifier (and the port
/// it listened on) for its device and two tokens — once (`ctx` is the PC's
/// anonymous request). Consumed as [`poll`] consumes an approved device
/// code (same records, the approver as the actor).
///
/// Errors: `FG-AUTH-0033` with `reason` = `unknown`, `consumed`,
/// `expired` (marked expired), `pkce_mismatch` or `redirect_mismatch`
/// (another host or port than the approved redirect's: only the unaudited
/// failure count is written), `too_many_attempts` (the
/// [`MAX_EXCHANGE_FAILURES`]th failure: the code is marked expired);
/// `FG-AUTH-0008 reason=active_limit` / `owner_disabled` as [`poll`].
pub async fn exchange(
    db: &Db,
    ctx: &ChangeContext,
    code: &AuthCode,
    code_verifier: &str,
    redirect_host: LoopbackHost,
    redirect_port: u16,
) -> Result<Connected, ForgeError> {
    let hash = code.sha256();
    type Row = (
        i64,
        String,
        Option<i64>,
        Option<String>,
        Option<String>,
        Option<i32>,
    );
    let row: Option<Row> = db
        .within("devices.exchange", async {
            let mut conn = db
                .write_pool()
                .acquire()
                .await
                .map_err(|e| query_error("devices.exchange.acquire", e))?;
            sqlx::query_as(
                "SELECT id, state, approved_by, code_challenge, redirect_host, redirect_port \
                 FROM forge.device_authorizations WHERE auth_code_hash = $1",
            )
            .bind(hash.as_slice())
            .fetch_optional(&mut *conn)
            .await
            .map_err(|e| query_error("devices.exchange.lookup", e))
        })
        .await?;
    let Some((id, state, approved_by, challenge, host, port)) = row else {
        return Err(invalid("unknown"));
    };
    match state.as_str() {
        "consumed" => return Err(invalid("consumed").with_context("authorization", id)),
        "approved" => {}
        _ => return Err(invalid("expired").with_context("authorization", id)),
    }
    let (Some(approver), Some(challenge), Some(host), Some(port)) =
        (approved_by, challenge, host, port)
    else {
        return Err(ForgeError::new(ErrorCode::CredentialDataInvalid)
            .with_context("reason", "loopback_fields_missing")
            .with_context("authorization", id));
    };
    let failure = if !device_code::pkce_matches(code_verifier, &challenge) {
        Some("pkce_mismatch")
    } else if host != redirect_host.as_str() || i32::from(redirect_port) != port {
        Some("redirect_mismatch")
    } else {
        None
    };
    if let Some(reason) = failure {
        return Err(failed_exchange(db, ctx, id, reason).await);
    }
    match consume(db, ctx, id, UserId::new(approver)).await? {
        Poll::Connected(c) => Ok(c),
        Poll::Pending | Poll::SlowDown | Poll::Denied | Poll::Expired => {
            Err(invalid("expired").with_context("authorization", id))
        }
    }
}

/// Count one failed exchange of authorization `id` (unaudited); the
/// [`MAX_EXCHANGE_FAILURES`]th marks it expired. The error to answer.
async fn failed_exchange(
    db: &Db,
    ctx: &ChangeContext,
    id: i64,
    reason: &'static str,
) -> ForgeError {
    let counted: Result<Option<i16>, ForgeError> = db
        .within("devices.exchange.failed", async {
            let mut conn = db
                .write_pool()
                .acquire()
                .await
                .map_err(|e| query_error("devices.exchange.failed.acquire", e))?;
            sqlx::query_scalar(
                "UPDATE forge.device_authorizations \
                 SET failed_exchanges = LEAST(failed_exchanges + 1, 10) \
                 WHERE id = $1 AND state = 'approved' RETURNING failed_exchanges",
            )
            .bind(id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(|e| query_error("devices.exchange.failed", e))
        })
        .await;
    match counted {
        // Answered meanwhile (consumed or expired): the plain refusal.
        Ok(None) => invalid(reason).with_context("authorization", id),
        Ok(Some(n)) if n < MAX_EXCHANGE_FAILURES => invalid(reason)
            .with_context("authorization", id)
            .with_context("failed_exchanges", n),
        Ok(Some(n)) => match expire_if(db, ctx, id, true).await {
            Ok(_) => invalid("too_many_attempts")
                .with_context("authorization", id)
                .with_context("last_failure", reason)
                .with_context("failed_exchanges", n),
            Err(e) => e
                .with_context("authorization", id)
                .with_context("last_failure", reason),
        },
        Err(e) => e
            .with_context("authorization", id)
            .with_context("last_failure", reason),
    }
}

// ── the PC's poll (the device code fallback) ─────────────────────────────

/// What the PC receives once: its device and the two tokens.
#[derive(Debug)]
pub struct Connected {
    pub device_id: i64,
    /// gstn and git (`is_agent = false`).
    pub personal: Issued,
    /// Claude Code (`is_agent = true`).
    pub agent: Issued,
}

/// The answer to a poll (RFC 8628 §3.5).
#[derive(Debug)]
pub enum Poll {
    /// `authorization_pending`.
    Pending,
    /// `slow_down`: polled again within [`POLL_INTERVAL`].
    SlowDown,
    /// `access_denied`.
    Denied,
    /// `expired_token`.
    Expired,
    /// The tokens, handed out this once.
    Connected(Connected),
}

/// The PC polls with its device code (`ctx` is the anonymous request, its
/// `source_ip` the PC's). The poll time is recorded unaudited; an expired
/// authorization is marked expired (`device_authorization.expired`); an
/// approved one is consumed: the device, its two tokens and the
/// `device_authorization.consumed`, `device.created` and two
/// `token.created` audit rows (with the `token.created` events), written
/// with the approver as the actor (the approval is their decision).
///
/// Errors: `FG-AUTH-0033 reason=unknown` (no authorization has this code)
/// or `reason=consumed` (the tokens were handed out already);
/// `FG-AUTH-0008 reason=active_limit` when the approver has fewer than two
/// free token slots (nothing written; the authorization stays approved
/// until it expires), `owner_disabled` for a disabled approver.
pub async fn poll(db: &Db, ctx: &ChangeContext, code: &DeviceCode) -> Result<Poll, ForgeError> {
    let hash = code.sha256();
    type Row = (i64, String, Option<i64>, bool, bool);
    let row: Option<Row> = db
        .within("devices.poll", async {
            let mut conn = db
                .write_pool()
                .acquire()
                .await
                .map_err(|e| query_error("devices.poll.acquire", e))?;
            // One statement: the slow_down check and the poll time are
            // decided together, so concurrent polls get one answer and
            // slow_down for the rest (a second UPDATE waits for the first's
            // row lock and then sees its poll time).
            let row: Option<Row> = sqlx::query_as(
                "WITH found AS (SELECT id, state, approved_by, expires_at \
                   FROM forge.device_authorizations WHERE device_code_hash = $1), \
                 touched AS (UPDATE forge.device_authorizations d SET last_polled_at = now() \
                   FROM found WHERE d.id = found.id AND d.state IN ('pending', 'approved') \
                   AND (d.last_polled_at IS NULL \
                        OR d.last_polled_at <= now() - make_interval(secs => $2)) \
                   RETURNING d.id) \
                 SELECT found.id, found.state, found.approved_by, \
                 NOT EXISTS (SELECT 1 FROM touched) AS too_fast, \
                 found.expires_at <= now() AS expired FROM found",
            )
            .bind(hash.as_slice())
            .bind(secs(POLL_INTERVAL) as f64)
            .fetch_optional(&mut *conn)
            .await
            .map_err(|e| query_error("devices.poll", e))?;
            Ok(row)
        })
        .await?;
    let Some((id, state, approved_by, too_fast, expired)) = row else {
        return Err(invalid("unknown"));
    };
    match state.as_str() {
        "consumed" => return Err(invalid("consumed").with_context("authorization", id)),
        "denied" => return Ok(Poll::Denied),
        "expired" => return Ok(Poll::Expired),
        "pending" | "approved" => {}
        other => {
            return Err(ForgeError::new(ErrorCode::CredentialDataInvalid)
                .with_context("reason", "unknown_authorization_state")
                .with_context("authorization", id)
                .with_context("raw", other.chars().take(32).collect::<String>()))
        }
    }
    if too_fast {
        return Ok(Poll::SlowDown);
    }
    if expired {
        return expire(db, ctx, id).await;
    }
    match approved_by {
        None => Ok(Poll::Pending),
        Some(approver) => consume(db, ctx, id, UserId::new(approver)).await,
    }
}

/// Mark a pending or approved authorization whose time is up as expired.
async fn expire(db: &Db, ctx: &ChangeContext, id: i64) -> Result<Poll, ForgeError> {
    expire_if(db, ctx, id, false).await
}

/// Mark a pending or approved authorization as expired: when its time is
/// up, or at once with `now` (too many failed exchanges).
async fn expire_if(db: &Db, ctx: &ChangeContext, id: i64, now: bool) -> Result<Poll, ForgeError> {
    let mut tx = ChangeTx::begin(db, ctx).await?;
    let state: Option<(String, bool)> = tx
        .step(|c| async move {
            sqlx::query_as(
                "SELECT state, expires_at <= now() FROM forge.device_authorizations \
                 WHERE id = $1 FOR UPDATE",
            )
            .bind(id)
            .fetch_optional(c)
            .await
            .map_err(|e| query_error("devices.expire.lock", e))
        })
        .await?;
    match state {
        Some((s, due)) if (due || now) && (s == "pending" || s == "approved") => {
            expire_on(&mut tx, id).await?;
            tx.commit(expired_record(id))
                .await?
                .require_recorded("device_authorization.expired")?;
            Ok(Poll::Expired)
        }
        Some((s, _)) if s == "consumed" => {
            tx.rollback("device_authorization.expired").await;
            Err(invalid("consumed").with_context("authorization", id))
        }
        _ => {
            // Another poll or the approval answered it first.
            tx.rollback("device_authorization.expired").await;
            Ok(Poll::Expired)
        }
    }
}

async fn consume(
    db: &Db,
    ctx: &ChangeContext,
    id: i64,
    approver: UserId,
) -> Result<Poll, ForgeError> {
    let mut ctx = ctx.clone(); // clone: the consumption is recorded as the approver's
    ctx.actor = Actor::User(approver);
    ctx.credential_id = None;
    let mut tx = ChangeTx::begin(db, &ctx).await?;
    let row: Option<(String, String, Option<i64>, bool)> = tx
        .step(|c| async move {
            sqlx::query_as(
                "SELECT state, client_name, approved_by, expires_at <= now() \
                 FROM forge.device_authorizations WHERE id = $1 FOR UPDATE",
            )
            .bind(id)
            .fetch_optional(c)
            .await
            .map_err(|e| query_error("devices.consume.lock", e))
        })
        .await?;
    let Some((state, client_name, approved_by, expired)) = row else {
        return Err(invalid("unknown"));
    };
    match state.as_str() {
        "approved" => {}
        "consumed" => {
            tx.rollback("device_authorization.consumed").await;
            return Err(invalid("consumed").with_context("authorization", id));
        }
        _ => {
            // Expired between the lookup and the lock.
            tx.rollback("device_authorization.consumed").await;
            return Ok(Poll::Expired);
        }
    }
    if approved_by != Some(approver.get()) {
        return Err(ForgeError::new(ErrorCode::Internal)
            .with_context("reason", "approver_changed")
            .with_context("authorization", id));
    }
    if expired {
        expire_on(&mut tx, id).await?;
        tx.commit(expired_record(id))
            .await?
            .require_recorded("device_authorization.expired")?;
        return Ok(Poll::Expired);
    }
    lock_owner(&mut tx, approver).await?;
    let active = tokens::active_on(&mut tx, approver).await?;
    if active + TOKENS_PER_DEVICE > MAX_ACTIVE_TOKENS {
        return Err(owner_refused("active_limit", approver.get())
            .with_context("limit", MAX_ACTIVE_TOKENS)
            .with_context("needed", TOKENS_PER_DEVICE));
    }
    let name = client_name.as_str();
    let request = ctx.request_id.as_str();
    let device_id: i64 = tx
        .step(|c| async move {
            sqlx::query_scalar(
                "INSERT INTO forge.devices (user_id, name, created_request_id) \
                 VALUES ($1, $2, $3) RETURNING id",
            )
            .bind(approver.get())
            .bind(name)
            .bind(request)
            .fetch_one(c)
            .await
            .map_err(|e| query_error("devices.consume.device", e))
        })
        .await?;
    let expires_secs = secs(DEVICE_TOKEN_EXPIRY);
    let personal_name = format!("gstn: {client_name}");
    let agent_name = format!("Claude Code: {client_name}");
    let (personal, personal_details) = tokens::insert_device_token(
        &mut tx,
        DeviceTokenRow {
            user: approver,
            name: &personal_name,
            scopes: DEVICE_SCOPES,
            expires_secs,
            is_agent: false,
            device_id,
            replaces: None,
        },
    )
    .await?;
    let (agent, agent_details) = tokens::insert_device_token(
        &mut tx,
        DeviceTokenRow {
            user: approver,
            name: &agent_name,
            scopes: DEVICE_SCOPES,
            expires_secs,
            is_agent: true,
            device_id,
            replaces: None,
        },
    )
    .await?;
    tx.step(|c| async move {
        sqlx::query(
            "UPDATE forge.device_authorizations SET state = 'consumed', device_id = $2, \
             consumed_at = now(), consumed_request_id = $3 WHERE id = $1",
        )
        .bind(id)
        .bind(device_id)
        .bind(request)
        .execute(c)
        .await
        .map_err(|e| query_error("devices.consume.update", e))
    })
    .await?;
    let token_ids = [personal.token_id, agent.token_id];
    let record = ChangeRecord {
        audit: entry(
            "device_authorization.consumed",
            AUTHZ_RESOURCE,
            id,
            json!({
                "authorization_id": id,
                "device_id": device_id,
                "user_id": approver.get(),
                "token_ids": token_ids,
            }),
        ),
        affected: vec![
            entry(
                "device.created",
                USER_RESOURCE,
                approver.get(),
                json!({
                    "device_id": device_id,
                    "user_id": approver.get(),
                    "authorization_id": id,
                    "token_ids": token_ids,
                }),
            ),
            token_entry(&personal_details, approver),
            token_entry(&agent_details, approver),
        ],
        events: vec![
            tokens::event(&personal_details, personal.token_id)?,
            tokens::event(&agent_details, agent.token_id)?,
        ],
    };
    tx.commit(record)
        .await?
        .require_recorded("device_authorization.consumed")?;
    Ok(Poll::Connected(Connected {
        device_id,
        personal,
        agent,
    }))
}

/// Lock the owner's row (serializes with `tokens::issue` and
/// `users::disable`) and require an active person.
async fn lock_owner(tx: &mut ChangeTx, user: UserId) -> Result<(), ForgeError> {
    let owner: Option<(String, String)> = tx
        .step(|c| async move {
            sqlx::query_as("SELECT kind, state FROM forge.users WHERE id = $1 FOR UPDATE")
                .bind(user.get())
                .fetch_optional(c)
                .await
                .map_err(|e| query_error("devices.owner", e))
        })
        .await?;
    let Some((kind, state)) = owner else {
        return Err(not_found("user"));
    };
    if kind != UserKind::Human.as_str() {
        return Err(owner_refused("owner_not_human", user.get()));
    }
    if state != "active" {
        return Err(owner_refused("owner_disabled", user.get()));
    }
    Ok(())
}

// ── rotation ─────────────────────────────────────────────────────────────

/// Replace the device token `token_id` (the credential of `ctx`; the
/// caller checks that it is the presented token), owned by `caller`, with a
/// new one: the same
/// owner, device, name, scopes and is_agent, [`DEVICE_TOKEN_EXPIRY`], and
/// `replaces_token_id = token_id`. One `token.rotated` audit row on the
/// owner and one `token.created` event. Not limited by the active-token
/// limit (ADR-0044 §5). The old token stays valid until the replacement is
/// first used or [`REPLACED_GRACE`] has passed.
///
/// Errors (nothing written): `FG-AUTH-0034` with `reason` =
/// `owner_mismatch` (the token is not `caller`'s), `not_device_bound`,
/// `revoked` (revoked or expired), `device_revoked`, `too_early` (with
/// `expires_at`); `FG-REPO-0005` for an unknown token; `FG-AUTH-0008
/// reason=owner_disabled`. A token already replaced is refused
/// `already_replaced` while its replacement is unused (the PC may have lost
/// the answer); once the replacement has been used it is a reuse: the whole
/// device is revoked ([`revoke_for_reuse`]) and the answer is `FG-AUTH-0035
/// reason=replaced_token_rotated`.
pub async fn rotate(
    db: &Db,
    ctx: &ChangeContext,
    token_id: i64,
    caller: UserId,
) -> Result<Issued, ForgeError> {
    let mut tx = ChangeTx::begin(db, ctx).await?;
    // Unlocked first: the owner and device to lock in order.
    let head: Option<(i64, Option<i64>)> = tx
        .step(|c| async move {
            sqlx::query_as("SELECT user_id, device_id FROM forge.tokens WHERE id = $1")
                .bind(token_id)
                .fetch_optional(c)
                .await
                .map_err(|e| query_error("devices.rotate.head", e))
        })
        .await?;
    let Some((user_id, device_id)) = head else {
        return Err(not_found("token"));
    };
    if user_id != caller.get() {
        tx.rollback("token.rotated").await;
        return Err(rotation_refused("owner_mismatch", token_id)
            .with_context("user", caller.get())
            .with_context("owner", user_id));
    }
    let Some(device_id) = device_id else {
        return Err(rotation_refused("not_device_bound", token_id));
    };
    let user = UserId::new(user_id);
    lock_owner(&mut tx, user).await?;
    let device_revoked: Option<bool> = tx
        .step(|c| async move {
            sqlx::query_scalar(
                "SELECT revoked_at IS NOT NULL FROM forge.devices WHERE id = $1 FOR SHARE",
            )
            .bind(device_id)
            .fetch_optional(c)
            .await
            .map_err(|e| query_error("devices.rotate.device", e))
        })
        .await?;
    if device_revoked != Some(false) {
        return Err(
            rotation_refused("device_revoked", token_id).with_context("device_id", device_id)
        );
    }
    type TokenRow = (
        String,
        String,
        Vec<String>,
        bool,
        bool,
        bool,
        bool,
        bool,
        String,
    );
    let row: Option<TokenRow> = tx
        .step(|c| async move {
            sqlx::query_as(
                "SELECT public_id, name, scopes, is_agent, \
                 revoked_at IS NOT NULL OR expires_at <= now(), \
                 EXISTS (SELECT 1 FROM forge.tokens r WHERE r.replaces_token_id = t.id), \
                 EXISTS (SELECT 1 FROM forge.tokens r WHERE r.replaces_token_id = t.id \
                   AND r.last_used_at IS NOT NULL), \
                 expires_at - now() >= make_interval(secs => $2), \
                 to_char(expires_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
                 FROM forge.tokens t WHERE id = $1 FOR UPDATE",
            )
            .bind(token_id)
            .bind(secs(ROTATION_WINDOW) as f64)
            .fetch_optional(c)
            .await
            .map_err(|e| query_error("devices.rotate.lock", e))
        })
        .await?;
    let Some((
        public_id,
        name,
        scopes,
        is_agent,
        dead,
        replaced,
        replacement_used,
        too_early,
        expires_at,
    )) = row
    else {
        return Err(not_found("token"));
    };
    if replaced && !replacement_used {
        // The PC may have lost the answer: refused, nothing revoked.
        return Err(
            rotation_refused("already_replaced", token_id).with_context("device_id", device_id)
        );
    }
    if replaced {
        // The replacement is in use elsewhere: two holders.
        tx.rollback("token.rotated").await;
        return Err(revoke_for_reuse(
            db,
            ctx,
            Reuse {
                reason: "replaced_token_rotated",
                token_id,
                device_id,
                user,
            },
        )
        .await);
    }
    if dead {
        return Err(rotation_refused("revoked", token_id));
    }
    if too_early {
        return Err(rotation_refused("too_early", token_id).with_context("expires_at", expires_at));
    }
    let scopes = tokens::parse_scopes(token_id, &public_id, &scopes)?;
    let (issued, details) = tokens::insert_device_token(
        &mut tx,
        DeviceTokenRow {
            user,
            name: &name,
            scopes: &scopes,
            expires_secs: secs(DEVICE_TOKEN_EXPIRY),
            is_agent,
            device_id,
            replaces: Some(token_id),
        },
    )
    .await?;
    let record = ChangeRecord {
        audit: entry(
            "token.rotated",
            USER_RESOURCE,
            user_id,
            json!({
                "token_id": issued.token_id,
                "replaces_token_id": token_id,
                "device_id": device_id,
                "user_id": user_id,
                "public_id": issued.token.public_id().as_str(),
                "expires_at": issued.expires_at,
                "is_agent": is_agent,
            }),
        ),
        affected: Vec::new(),
        events: vec![tokens::event(&details, issued.token_id)?],
    };
    tx.commit(record).await?.require_recorded("token.rotated")?;
    Ok(issued)
}

/// The first use of `token_id` (by its owner `user`, request `request_id`)
/// retires the token it replaced, if that is still live: one
/// `token.revoked` audit row and event (`revoked_reason = 'rotated'`).
/// Returns whether a token was retired. Called by `tokens::authenticate`.
pub(crate) async fn retire_replaced(
    db: &Db,
    request_id: &RequestId,
    token_id: i64,
    user: UserId,
) -> Result<bool, ForgeError> {
    let mut ctx = ChangeContext::new(Actor::User(user), request_id.clone());
    ctx.credential_id = Some(token_id);
    retire(db, &ctx, token_id).await
}

async fn retire(db: &Db, ctx: &ChangeContext, token_id: i64) -> Result<bool, ForgeError> {
    let mut tx = ChangeTx::begin(db, ctx).await?;
    let old: Option<(i64, i64, String)> = tx
        .step(|c| async move {
            sqlx::query_as(
                "SELECT o.id, o.user_id, o.public_id FROM forge.tokens n \
                 JOIN forge.tokens o ON o.id = n.replaces_token_id \
                 WHERE n.id = $1 AND o.revoked_at IS NULL FOR UPDATE OF o",
            )
            .bind(token_id)
            .fetch_optional(c)
            .await
            .map_err(|e| query_error("devices.retire.lock", e))
        })
        .await?;
    let Some((old_id, user_id, public_id)) = old else {
        tx.rollback("token.revoked").await;
        return Ok(false);
    };
    tx.step(|c| async move {
        sqlx::query(
            "UPDATE forge.tokens SET revoked_at = now(), revoked_reason = 'rotated' WHERE id = $1",
        )
        .bind(old_id)
        .execute(c)
        .await
        .map_err(|e| query_error("devices.retire.update", e))
    })
    .await?;
    let details = AuditDetails::TokenRevoked {
        token_id: old_id,
        user: UserId::new(user_id),
        public_id,
    };
    tx.commit(tokens::with_event(&details, user_id, old_id)?)
        .await?
        .require_recorded(details.action())?;
    Ok(true)
}

/// What one sweep run did: the rows it finished, and each row that failed
/// (the run goes on past a failed row; the caller logs each with its
/// `error_code`).
#[derive(Debug, Default)]
pub struct Swept {
    pub done: u64,
    pub failed: Vec<(i64, ForgeError)>,
}

/// Retire up to `max` replaced tokens whose replacement is older than
/// [`REPLACED_GRACE`] and was never used (the worker's sweep; `ctx` is the
/// system's). Each is its own change (row-locked, so two workers never
/// retire one twice); `failed` names the replacement token ids.
pub async fn sweep_replaced(db: &Db, ctx: &ChangeContext, max: i64) -> Result<Swept, ForgeError> {
    let ids: Vec<i64> = db
        .within("devices.sweep_replaced", async {
            let mut conn = db
                .write_pool()
                .acquire()
                .await
                .map_err(|e| query_error("devices.sweep_replaced.acquire", e))?;
            sqlx::query_scalar(
                "SELECT n.id FROM forge.tokens n JOIN forge.tokens o ON o.id = n.replaces_token_id \
                 WHERE o.revoked_at IS NULL AND n.created_at <= now() - make_interval(secs => $1) \
                 ORDER BY n.id LIMIT $2",
            )
            .bind(secs(REPLACED_GRACE) as f64)
            .bind(max)
            .fetch_all(&mut *conn)
            .await
            .map_err(|e| query_error("devices.sweep_replaced", e))
        })
        .await?;
    let mut swept = Swept::default();
    for id in ids {
        match retire(db, ctx, id).await {
            Ok(true) => swept.done += 1,
            Ok(false) => {}
            Err(e) => swept.failed.push((id, e)),
        }
    }
    Ok(swept)
}

/// Mark up to `max` pending or approved authorizations past their time as
/// expired (the worker's sweep; `ctx` is the system's): one
/// `device_authorization.expired` audit row each, its own change (the row
/// is re-checked under its lock). `failed` names the authorization ids.
pub async fn sweep_expired_authorizations(
    db: &Db,
    ctx: &ChangeContext,
    max: i64,
) -> Result<Swept, ForgeError> {
    let ids: Vec<i64> = db
        .within("devices.sweep_expired", async {
            let mut conn = db
                .write_pool()
                .acquire()
                .await
                .map_err(|e| query_error("devices.sweep_expired.acquire", e))?;
            sqlx::query_scalar(
                "SELECT id FROM forge.device_authorizations \
                 WHERE state IN ('pending', 'approved') AND expires_at <= now() \
                 ORDER BY expires_at, id LIMIT $1",
            )
            .bind(max)
            .fetch_all(&mut *conn)
            .await
            .map_err(|e| query_error("devices.sweep_expired", e))
        })
        .await?;
    let mut swept = Swept::default();
    for id in ids {
        match expire(db, ctx, id).await {
            Ok(Poll::Expired) => swept.done += 1,
            // Answered meanwhile (consumed, or another sweep).
            Ok(Poll::Pending | Poll::SlowDown | Poll::Denied | Poll::Connected(_)) => {}
            Err(e) if e.code() == ErrorCode::DeviceCodeInvalid => {}
            Err(e) => swept.failed.push((id, e)),
        }
    }
    Ok(swept)
}

// ── reuse detection ──────────────────────────────────────────────────────

/// A replaced device token presented again (ADR-0044 §5).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Reuse {
    /// `replaced_token_rotated` or `rotated_token_used`.
    pub reason: &'static str,
    pub token_id: i64,
    pub device_id: i64,
    /// The owner.
    pub user: UserId,
}

/// Revoke the whole device of a reused token, as the system (one
/// `device.revoked` audit row with `reason = token_reuse`), and return the
/// alert to answer: `FG-AUTH-0035` with `reason`, `token_id`, `device_id`,
/// `user`, and `revoke=failed` / `revoke_error` when the revocation itself
/// failed (the device is then still connected).
pub(crate) async fn revoke_for_reuse(db: &Db, ctx: &ChangeContext, reuse: Reuse) -> ForgeError {
    let mut system = ChangeContext::new(Actor::System, ctx.request_id.clone()); // clone: the same request
    system.actor_label = Some(REUSE_ACTOR_LABEL.to_owned());
    system.source_ip = ctx.source_ip;
    system.credential_id = Some(reuse.token_id);
    let err = ForgeError::new(ErrorCode::DeviceTokenReuseDetected)
        .with_context("reason", reuse.reason)
        .with_context("token_id", reuse.token_id)
        .with_context("device_id", reuse.device_id)
        .with_context("user", reuse.user.get());
    match revoke_with(db, &system, reuse.device_id, Some("token_reuse")).await {
        Ok(RevokeOutcome::Revoked { tokens }) => err.with_context("revoked_tokens", tokens),
        Ok(RevokeOutcome::AlreadyRevoked) => err.with_context("revoke", "already_revoked"),
        Err(e) => err
            .with_context("revoke", "failed")
            .with_context("revoke_error", e.code().id()),
    }
}

// ── the owner's PCs ──────────────────────────────────────────────────────

/// One connected PC as its owner's list shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    pub device_id: i64,
    pub name: String,
    /// RFC 3339, UTC.
    pub created_at: String,
    pub last_seen_at: Option<String>,
    pub revoked_at: Option<String>,
    /// Its tokens that are neither revoked nor expired.
    pub active_tokens: i64,
}

/// The owner's PCs, newest first (revoked ones included). Read pool.
pub async fn list(db: &Db, user: UserId) -> Result<Vec<DeviceInfo>, ForgeError> {
    type Row = (i64, String, String, Option<String>, Option<String>, i64);
    let rows: Vec<Row> = db
        .within("devices.list", async {
            let mut conn = db.acquire().await?;
            sqlx::query_as(
                "SELECT d.id, d.name, \
                 to_char(d.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
                 to_char(d.last_seen_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
                 to_char(d.revoked_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
                 (SELECT count(*) FROM forge.tokens t WHERE t.device_id = d.id \
                    AND t.revoked_at IS NULL AND t.expires_at > now()) \
                 FROM forge.devices d WHERE d.user_id = $1 ORDER BY d.created_at DESC, d.id DESC",
            )
            .bind(user.get())
            .fetch_all(&mut *conn)
            .await
            .map_err(|e| read_query_error("devices.list", e))
        })
        .await?;
    Ok(rows
        .into_iter()
        .map(
            |(device_id, name, created_at, last_seen_at, revoked_at, active_tokens)| DeviceInfo {
                device_id,
                name,
                created_at,
                last_seen_at,
                revoked_at,
                active_tokens,
            },
        )
        .collect())
}

/// The device of token `token_id` and its owner (`None`: no such token or
/// not bound to a device). Read pool: the loader of a device's revocation.
pub async fn device_of_token(db: &Db, token_id: i64) -> Result<Option<(i64, UserId)>, ForgeError> {
    let row: Option<(Option<i64>, i64)> = db
        .within("devices.device_of_token", async {
            let mut conn = db.acquire().await?;
            sqlx::query_as("SELECT device_id, user_id FROM forge.tokens WHERE id = $1")
                .bind(token_id)
                .fetch_optional(&mut *conn)
                .await
                .map_err(|e| read_query_error("devices.device_of_token", e))
        })
        .await?;
    Ok(row.and_then(|(device, user)| device.map(|d| (d, UserId::new(user)))))
}

/// The owner of device `device_id` (`None`: absent). Read pool.
pub async fn owner(db: &Db, device_id: i64) -> Result<Option<UserId>, ForgeError> {
    let owner: Option<i64> = db
        .within("devices.owner", async {
            let mut conn = db.acquire().await?;
            sqlx::query_scalar("SELECT user_id FROM forge.devices WHERE id = $1")
                .bind(device_id)
                .fetch_optional(&mut *conn)
                .await
                .map_err(|e| read_query_error("devices.owner", e))
        })
        .await?;
    Ok(owner.map(UserId::new))
}

/// What [`revoke`] did.
#[must_use = "AlreadyRevoked wrote nothing; callers report it differently"]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevokeOutcome {
    /// The device and `tokens` live tokens were revoked.
    Revoked { tokens: usize },
    /// Already revoked: nothing was written.
    AlreadyRevoked,
}

/// Disconnect a PC: `devices.revoked_at` and every live token of it
/// (`revoked_reason = 'device_revoked'`) in one change — one `device.revoked`
/// audit row and one `token.revoked` audit row and event per token. An
/// unknown device is `FG-REPO-0005 resource=device`.
///
/// It does not check who owns the device: the caller decides with
/// `authorize()` on [`owner`] first (as `tokens::revoke`).
pub async fn revoke(
    db: &Db,
    ctx: &ChangeContext,
    device_id: i64,
) -> Result<RevokeOutcome, ForgeError> {
    revoke_with(db, ctx, device_id, None).await
}

/// [`revoke`], with a `reason` in the `device.revoked` audit row (the
/// reuse detection's `token_reuse`).
async fn revoke_with(
    db: &Db,
    ctx: &ChangeContext,
    device_id: i64,
    reason: Option<&'static str>,
) -> Result<RevokeOutcome, ForgeError> {
    let mut tx = ChangeTx::begin(db, ctx).await?;
    let row: Option<(i64, bool)> = tx
        .step(|c| async move {
            sqlx::query_as(
                "SELECT user_id, revoked_at IS NOT NULL FROM forge.devices WHERE id = $1 FOR UPDATE",
            )
            .bind(device_id)
            .fetch_optional(c)
            .await
            .map_err(|e| query_error("devices.revoke.lock", e))
        })
        .await?;
    let Some((user_id, revoked)) = row else {
        return Err(not_found("device"));
    };
    if revoked {
        tx.rollback("device.revoked").await;
        return Ok(RevokeOutcome::AlreadyRevoked);
    }
    tx.step(|c| async move {
        sqlx::query("UPDATE forge.devices SET revoked_at = now() WHERE id = $1")
            .bind(device_id)
            .execute(c)
            .await
            .map_err(|e| query_error("devices.revoke.device", e))
    })
    .await?;
    let revoked_tokens: Vec<(i64, String)> = tx
        .step(|c| async move {
            sqlx::query_as(
                "UPDATE forge.tokens SET revoked_at = now(), revoked_reason = 'device_revoked' \
                 WHERE device_id = $1 AND revoked_at IS NULL RETURNING id, public_id",
            )
            .bind(device_id)
            .fetch_all(c)
            .await
            .map_err(|e| query_error("devices.revoke.tokens", e))
        })
        .await?;
    let user = UserId::new(user_id);
    let token_ids: Vec<i64> = revoked_tokens.iter().map(|(id, _)| *id).collect();
    let mut affected = Vec::with_capacity(revoked_tokens.len());
    let mut events = Vec::with_capacity(revoked_tokens.len());
    for (token_id, public_id) in revoked_tokens {
        let details = AuditDetails::TokenRevoked {
            token_id,
            user,
            public_id,
        };
        affected.push(token_entry(&details, user));
        events.push(tokens::event(&details, token_id)?);
    }
    let count = token_ids.len();
    tx.commit(ChangeRecord {
        audit: entry(
            "device.revoked",
            USER_RESOURCE,
            user_id,
            match reason {
                Some(reason) => json!({
                    "device_id": device_id,
                    "user_id": user_id,
                    "token_ids": token_ids,
                    "reason": reason,
                }),
                None => {
                    json!({ "device_id": device_id, "user_id": user_id, "token_ids": token_ids })
                }
            },
        ),
        affected,
        events,
    })
    .await?
    .require_recorded("device.revoked")?;
    Ok(RevokeOutcome::Revoked { tokens: count })
}

#[cfg(test)]
mod tests;
