//! Connecting a PC (plan 24 P2, ADR-0044): the routes of the browser
//! loopback flow (primary), the device-code flow (fallback), one's own PCs
//! and the device token's rotation.
//!
//! - `POST /api/v1/device-connections` (`DeviceConnectStart`, public): a
//!   PC starts a device-code connection. Counted per client address
//!   ([`START_LIMIT`] a minute, `FG-WEB-0010`, ADR-0044 §9), before the
//!   body is read.
//! - `POST /api/v1/device-connections/token` (`DeviceConnectToken`,
//!   public): the device-code poll (`grant_type = device_code`) or the
//!   loopback exchange (`grant_type = loopback`, with the PKCE verifier and
//!   the host and port gstn listened on). Counted per client address apart
//!   ([`TOKEN_LIMIT`] a minute: ten PCs polling every 5 seconds behind one
//!   address; each code's own pace is `slow_down`). The
//!   poll's answers that are not the tokens (`authorization_pending`,
//!   `slow_down`, `access_denied`, `expired_token`) are a `200` with that
//!   `status` — not errors: they are the poll's normal answers, and gstn is
//!   the only client (ADR-0044 §8).
//! - `GET /api/v1/user/device-connections/pending?user_code=`,
//!   `POST …/decide`, `POST …/loopback` (`DeviceConnectApprove`): the
//!   person's session only (never a token), state-changing ones `POST` with
//!   the session's CSRF checks (`crate::csrf`). The loopback consent sends
//!   back the PC name and the port the page showed: they are bound into the
//!   code. A device-code approval from another address than the PC's needs
//!   `confirm_other_address: true` (`FG-AUTH-0036`), and so does one where
//!   either address is unknown. Failed `user_code` lookups are limited per
//!   person ([`CODE_FAILURE_LIMIT`] per [`CODE_FAILURE_WINDOW`]).
//! - `GET /api/v1/user/devices` (`DeviceList`), `DELETE
//!   /api/v1/user/devices/{id}` (`DeviceRevoke`): one's own PCs.
//! - `POST /api/v1/user/device-token/rotate` (`DeviceTokenRotate`): the
//!   presented device token's replacement (a token only).
//!
//! The client address is the socket peer, or — only from a peer in
//! `server.trusted_proxies` — the rightmost untrusted `X-Forwarded-For`
//! entry (`crate::server::client_addr`). Behind nginx without that setting
//! every PC is the proxy: one shared bucket, every approval confirmed.
//!
//! Each outcome is one structured event (`forge.device.*`, with
//! `request_id`), the source of the connection counters; failures are
//! logged once by the error path with their `error_code`.

use std::time::{Duration, Instant};

use axum::http::header::RETRY_AFTER;
use axum::http::request::Parts;
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use forge_auth::{DeviceCtx, InstanceCtx, TokenCtx, TokenOwnerCtx};
use forge_core::{parse_positive_id, UserId};
use forge_errors::{ErrorCode, ForgeError};
use forge_hosting::devices::{
    loopback_redirect, Connected, DeviceDecision, DeviceInfo, IssuedDeviceToken, LoopbackHost,
    LoopbackRequest, Poll,
};
use forge_hosting::WriteRequest;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::app::AppState;
use crate::body::{param_invalid, request_invalid};
use crate::registry::{BodyLoader, Dispatched, LoadFuture, Loader, Lookup, QueryParam};
use crate::routes::auth::{LoginLimiter, LOGIN_WINDOW};
use crate::routes::namespaces::CallerLimiter;
use crate::routes::write::{absent, absent_because, bounded, hosting, json, no_store, own};
use crate::server::ClientAddr;

/// `POST`: a PC starts a device-code connection.
pub const START: &str = "/api/v1/device-connections";
/// `POST`: a PC receives its tokens.
pub const TOKEN: &str = "/api/v1/device-connections/token";
/// `GET ?user_code=`: the pending device-code connection, for the approval page.
pub const PENDING: &str = "/api/v1/user/device-connections/pending";
/// `POST`: approve or deny a device-code connection.
pub const DECIDE: &str = "/api/v1/user/device-connections/decide";
/// `POST`: the loopback consent (「接続する」).
pub const LOOPBACK: &str = "/api/v1/user/device-connections/loopback";
/// `GET`: the caller's PCs.
pub const COLLECTION: &str = "/api/v1/user/devices";
/// `DELETE`: disconnect one of them.
pub const ONE: &str = "/api/v1/user/devices/{id}";
const PREFIX: &str = "/api/v1/user/devices/";
/// `POST`: the presented device token's replacement.
pub const ROTATE: &str = "/api/v1/user/device-token/rotate";
/// The device-code entry page (the SPA, P3).
pub const VERIFICATION_PATH: &str = "/-/connect/device";
/// The loopback consent page (the SPA, P3; gstn opens it with
/// `?redirect_port&state&code_challenge&client_name`).
pub const CONSENT_PATH: &str = "/-/connect";
/// `GET …/pending`'s query.
pub const PENDING_QUERY: &[QueryParam] = &[QueryParam {
    name: "user_code",
    description: "As shown on the PC (`XXXX-XXXX`; case, `-` and spaces ignored)",
    integer_range: None,
}];
/// The largest body of these routes.
pub const MAX_BODY: usize = 2048;
/// Device-code starts per client address and minute.
pub const START_LIMIT: u32 = crate::routes::auth::LOGIN_LIMIT;
/// Token requests (polls, exchanges) per client address and minute: a PC
/// polls every 5 seconds (12 a minute), so ten PCs behind one address.
pub const TOKEN_LIMIT: u32 = 120;
/// Failed `user_code` lookups (pending / decide) per person and window.
pub const CODE_FAILURE_LIMIT: u32 = 10;
pub const CODE_FAILURE_WINDOW: Duration = Duration::from_secs(600);

/// The limiter of failed `user_code` lookups (one per server).
pub fn code_failure_limiter() -> CallerLimiter {
    CallerLimiter::new("device_user_code", CODE_FAILURE_LIMIT, CODE_FAILURE_WINDOW)
}

/// Why a caller without a user (a runner, a job) has no PCs.
const WITHOUT_USER: &str = "device_route_without_user";

// ── bodies ──────────────────────────────────────────────────────────────

/// `POST /api/v1/device-connections`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartBody {
    /// The PC's name (1..=80 characters).
    pub client_name: String,
}

/// The started device-code connection (RFC 8628 §3.2).
#[derive(Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct StartAnswer {
    /// The PC's secret for its polls. Never shown to the person.
    pub device_code: String,
    /// What the person types on the approval page (`XXXX-XXXX`).
    pub user_code: String,
    pub verification_uri: String,
    /// Seconds.
    pub expires_in: u64,
    /// Seconds between polls.
    pub interval: u64,
}

impl std::fmt::Debug for StartAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StartAnswer")
            .field("device_code", &crate::routes::tokens::REDACTED)
            .field("user_code", &self.user_code)
            .field("expires_in", &self.expires_in)
            .finish()
    }
}

/// `POST /api/v1/device-connections/token`.
#[derive(Debug, Deserialize)]
#[serde(tag = "grant_type", rename_all = "snake_case", deny_unknown_fields)]
pub enum TokenBody {
    /// The device-code poll.
    DeviceCode { device_code: String },
    /// The loopback exchange.
    Loopback {
        code: String,
        code_verifier: String,
        /// `127.0.0.1` or `[::1]`.
        redirect_host: String,
        redirect_port: u16,
    },
}

/// One device token, its secret shown this once.
#[derive(Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct DeviceTokenBody {
    #[schema(minimum = 1)]
    pub id: i64,
    pub public_id: String,
    pub expires_at: String,
    /// The whole token. Store it now.
    pub token: String,
}

impl std::fmt::Debug for DeviceTokenBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceTokenBody")
            .field("id", &self.id)
            .field("public_id", &self.public_id)
            .field("token", &crate::routes::tokens::REDACTED)
            .finish()
    }
}

fn token_body(issued: &IssuedDeviceToken) -> DeviceTokenBody {
    DeviceTokenBody {
        id: issued.token_id,
        public_id: issued.token.public_id().as_str().to_owned(),
        expires_at: issued.expires_at.clone(), // clone: the issued token is borrowed
        token: issued.token.reveal(),
    }
}

/// The PC's device and its two tokens.
#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ConnectionBody {
    #[schema(minimum = 1)]
    pub device_id: i64,
    /// gstn and git (`is_agent = false`).
    pub personal: DeviceTokenBody,
    /// Claude Code (`is_agent = true`).
    pub agent: DeviceTokenBody,
}

/// The answer to a token request.
#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct TokenAnswer {
    /// `connected`, `authorization_pending`, `slow_down`, `access_denied`
    /// or `expired_token`.
    pub status: String,
    /// Seconds to wait before the next poll (not for `connected`).
    #[schema(required = true)]
    pub interval: Option<u64>,
    /// Only with `connected`.
    #[schema(required = true)]
    pub connection: Option<ConnectionBody>,
}

/// `GET …/pending`: what the approval page shows.
#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PendingBody {
    pub client_name: String,
    /// The address the PC started from.
    #[schema(required = true)]
    pub requested_ip: Option<String>,
    /// The PC started from another address than this browser's: the
    /// approval needs `confirm_other_address`.
    pub address_differs: bool,
    pub expires_at: String,
}

/// `POST …/decide`.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct DecideBody {
    /// As shown on the PC (`XXXX-XXXX`; case, `-` and spaces ignored).
    pub user_code: String,
    /// `approve` or `deny`.
    pub decision: String,
    /// The person confirmed that the PC is elsewhere (needed to approve
    /// when the addresses differ; default false).
    pub confirm_other_address: Option<bool>,
}

/// What `…/decide` did.
#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct DecidedBody {
    /// `approved` or `denied`.
    pub state: String,
    pub address_differs: bool,
}

/// `POST …/loopback`: the consent page's 「接続する」.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct LoopbackBody {
    /// The PC name the page showed.
    pub client_name: String,
    /// PKCE S256 (43 characters of base64url).
    pub code_challenge: String,
    /// `127.0.0.1` (default) or `[::1]`.
    pub redirect_host: Option<String>,
    /// The port the page showed (1024..=65535).
    pub redirect_port: u16,
    /// gstn's `state`, returned as is.
    pub state: String,
}

/// Where the browser goes next (only `http://127.0.0.1:<port>/callback`
/// or `http://[::1]:<port>/callback`).
#[derive(Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RedirectBody {
    pub redirect_url: String,
}

impl std::fmt::Debug for RedirectBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RedirectBody")
            .field("redirect_url", &crate::routes::tokens::REDACTED)
            .finish()
    }
}

/// One connected PC.
#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct DeviceBody {
    #[schema(minimum = 1)]
    pub id: i64,
    pub name: String,
    pub created_at: String,
    #[schema(required = true)]
    pub last_seen_at: Option<String>,
    #[schema(required = true)]
    pub revoked_at: Option<String>,
    pub active_tokens: i64,
}

/// The caller's PCs.
#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct DeviceList {
    pub items: Vec<DeviceBody>,
}

fn device_body(d: &DeviceInfo) -> DeviceBody {
    DeviceBody {
        id: d.device_id,
        name: d.name.clone(), // clone: the row is borrowed
        created_at: d.created_at.clone(),
        last_seen_at: d.last_seen_at.clone(),
        revoked_at: d.revoked_at.clone(),
        active_tokens: d.active_tokens,
    }
}

// ── helpers ─────────────────────────────────────────────────────────────

fn respond(ctx: &crate::Ctx, status: StatusCode, body: Result<Value, ForgeError>) -> Response {
    match body {
        Ok(body) => no_store(status, body),
        Err(e) => ctx.fail(e).into_response(),
    }
}

fn write_req(ctx: &crate::Ctx, credential_id: Option<i64>) -> WriteRequest {
    WriteRequest {
        request_id: ctx.request_id.clone(), // clone: the context stays for the error path
        credential_id,
    }
}

/// Count one anonymous request of `client` (ADR-0044 §9), before its body
/// is read: `FG-WEB-0010` with `Retry-After` over the limit; a request
/// without a peer (only outside the server) is `FG-SYS-0001
/// reason=peer_missing`. An unknown client counts on its proxy.
fn admit_client(
    limiter: &LoginLimiter,
    client: Option<ClientAddr>,
    route: &'static str,
) -> Result<ClientAddr, (ForgeError, Option<u64>)> {
    let Some(client) = client else {
        return Err((
            ForgeError::new(ErrorCode::Internal).with_context("reason", "peer_missing"),
            None,
        ));
    };
    limiter
        .check(client.limit_key(), Instant::now())
        .map(|()| client)
        .map_err(|retry| {
            (
                ForgeError::new(ErrorCode::RateLimited)
                    .with_context("route", route)
                    .with_context("limit", limiter.limit())
                    .with_context("window_s", LOGIN_WINDOW.as_secs()),
                Some(retry),
            )
        })
}

fn refused(ctx: &crate::Ctx, (err, retry): (ForgeError, Option<u64>)) -> Response {
    let mut res = ctx.fail(err).into_response();
    if let Some(retry) = retry {
        res.headers_mut()
            .insert(RETRY_AFTER, HeaderValue::from(retry));
    }
    res
}

fn found<R>(ctx: R) -> Lookup<R> {
    Lookup::Found {
        ctx,
        canonical: None,
        tombstone: None,
        project: None,
        group: None,
    }
}

// ── the PC's anonymous routes ───────────────────────────────────────────

/// `POST /api/v1/device-connections` → `200` with the codes.
pub async fn start(state: AppState, request: Dispatched<InstanceCtx>) -> Response {
    let client = request.client(&state.trusted_proxies);
    let source = match admit_client(&state.device_start_limiter, client, "device_start") {
        Ok(c) => c.known(),
        Err(e) => return refused(request.ctx(), e),
    };
    let p = request.into_public_json::<StartBody>(MAX_BODY).await;
    let built = async {
        let body = p.input?;
        let started = hosting(&state)?
            .start_device_authorization(
                &p.proof,
                &write_req(&p.ctx, None),
                source,
                &body.client_name,
            )
            .await?;
        tracing::info!(
            target: "forge_web::devices",
            request_id = %p.ctx.request_id,
            authorization = started.authorization_id,
            "forge.device.connect_started"
        );
        let base = state.web_origin.as_deref().unwrap_or("");
        json(StartAnswer {
            device_code: started.device_code.reveal(),
            user_code: started.user_code.display(),
            verification_uri: format!("{base}{VERIFICATION_PATH}"),
            expires_in: started.expires_in.as_secs(),
            interval: started.interval.as_secs(),
        })
    }
    .await;
    respond(&p.ctx, StatusCode::OK, built)
}

fn connected(c: &Connected) -> TokenAnswer {
    TokenAnswer {
        status: "connected".to_owned(),
        interval: None,
        connection: Some(ConnectionBody {
            device_id: c.device_id,
            personal: token_body(&c.personal),
            agent: token_body(&c.agent),
        }),
    }
}

fn waiting(status: &str, interval: u64) -> TokenAnswer {
    TokenAnswer {
        status: status.to_owned(),
        interval: Some(interval),
        connection: None,
    }
}

/// `POST /api/v1/device-connections/token` → `200` (see the module docs).
pub async fn token(state: AppState, request: Dispatched<InstanceCtx>) -> Response {
    let client = request.client(&state.trusted_proxies);
    let source = match admit_client(&state.device_token_limiter, client, "device_token") {
        Ok(c) => c.known(),
        Err(e) => return refused(request.ctx(), e),
    };
    let p = request.into_public_json::<TokenBody>(MAX_BODY).await;
    let built = async {
        let hosting = hosting(&state)?;
        let req = write_req(&p.ctx, None);
        let interval = forge_hosting::devices::POLL_INTERVAL.as_secs();
        let (answer, flow) = match p.input? {
            TokenBody::DeviceCode { device_code } => {
                let poll = hosting
                    .poll_device_authorization(&p.proof, &req, source, &device_code)
                    .await?;
                let answer = match poll {
                    Poll::Connected(c) => connected(&c),
                    Poll::Pending => waiting("authorization_pending", interval),
                    Poll::SlowDown => waiting("slow_down", interval + interval),
                    Poll::Denied => waiting("access_denied", interval),
                    Poll::Expired => waiting("expired_token", interval),
                };
                (answer, "device_code")
            }
            TokenBody::Loopback {
                code,
                code_verifier,
                redirect_host,
                redirect_port,
            } => {
                let host = LoopbackHost::parse(&redirect_host)
                    .ok_or_else(|| field_invalid("redirect_host", "not_loopback"))?;
                let c = hosting
                    .exchange_loopback_code(
                        &p.proof,
                        &req,
                        source,
                        &code,
                        &code_verifier,
                        host,
                        redirect_port,
                    )
                    .await?;
                (connected(&c), "loopback")
            }
        };
        if let Some(c) = &answer.connection {
            tracing::info!(
                target: "forge_web::devices",
                request_id = %p.ctx.request_id,
                device_id = c.device_id,
                flow,
                "forge.device.connected"
            );
        }
        json(answer)
    }
    .await;
    respond(&p.ctx, StatusCode::OK, built)
}

fn field_invalid(field: &'static str, rule: &'static str) -> ForgeError {
    request_invalid("field_invalid")
        .with_context("field", field)
        .with_context("rule", rule)
}

// ── the person's routes ─────────────────────────────────────────────────

/// The caller's own `TokenOwnerCtx` (approve, list).
pub struct Own;

impl Loader<AppState> for Own {
    type Ctx = TokenOwnerCtx;
    fn load<'a>(
        &'a self,
        _: &'a AppState,
        _: &'a Parts,
        viewer: Option<UserId>,
    ) -> LoadFuture<'a, TokenOwnerCtx> {
        Box::pin(async move { Ok(own(viewer, WITHOUT_USER, TokenOwnerCtx::new)) })
    }
}

/// The caller's own `TokenOwnerCtx`, for a body route.
pub struct OwnWith;

impl<B: Send + Sync> BodyLoader<AppState, B> for OwnWith {
    type Ctx = TokenOwnerCtx;
    fn load<'a>(
        &'a self,
        _: &'a AppState,
        _: &'a Parts,
        _: &'a B,
        viewer: Option<UserId>,
    ) -> LoadFuture<'a, TokenOwnerCtx> {
        Box::pin(async move { Ok(own(viewer, WITHOUT_USER, TokenOwnerCtx::new)) })
    }
}

fn user_code_param(query: Option<&str>) -> Result<String, ForgeError> {
    url::form_urlencoded::parse(query.unwrap_or_default().as_bytes())
        .find(|(k, _)| k == "user_code")
        .map(|(_, v)| v.into_owned())
        .ok_or_else(|| param_invalid("user_code", "missing"))
}

/// The PC's and the browser's addresses are not known to be the same: they
/// differ, or either is unknown (the page asks the second confirmation).
fn differs(a: Option<&str>, b: Option<std::net::IpAddr>) -> bool {
    let canonical = |ip: std::net::IpAddr| match ip {
        std::net::IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map_or(std::net::IpAddr::V6(v6), std::net::IpAddr::V4),
        v4 => v4,
    };
    match (a.and_then(|s| s.parse::<std::net::IpAddr>().ok()), b) {
        (Some(a), Some(b)) => canonical(a) != canonical(b),
        _ => true,
    }
}

/// `GET …/pending?user_code=` → `200`, or `FG-AUTH-0033
/// reason=unknown_user_code` when none is pending.
pub async fn pending(state: AppState, request: Dispatched<TokenOwnerCtx>) -> Response {
    let peer = request
        .client(&state.trusted_proxies)
        .and_then(ClientAddr::known);
    let code = user_code_param(request.raw_query());
    let w = request.into_write();
    let person = *w.proof.id();
    let slot = match state.device_code_failures.reserve(person, Instant::now()) {
        Ok(slot) => slot,
        Err(retry) => return refused(&w.ctx, code_refusal(&state, retry)),
    };
    let built = async {
        let code = code?;
        let found = bounded(
            &state,
            "device_pending",
            hosting(&state)?.pending_device_authorization(&w.proof, &code),
        )
        .await?;
        let Some(found) = found else {
            return Err(ForgeError::new(ErrorCode::DeviceCodeInvalid)
                .with_context("reason", "unknown_user_code"));
        };
        json(PendingBody {
            address_differs: differs(found.requested_ip.as_deref(), peer),
            client_name: found.client_name,
            requested_ip: found.requested_ip,
            expires_at: found.expires_at,
        })
    }
    .await;
    settle_code_slot(&state, person, slot, &built);
    respond(&w.ctx, StatusCode::OK, built)
}

/// `POST …/decide` → `200`.
pub async fn decide(state: AppState, request: Dispatched<TokenOwnerCtx, DecideBody>) -> Response {
    let peer = request
        .client(&state.trusted_proxies)
        .and_then(ClientAddr::known);
    let w = request.into_write();
    let person = *w.proof.id();
    let slot = match state.device_code_failures.reserve(person, Instant::now()) {
        Ok(slot) => slot,
        Err(retry) => return refused(&w.ctx, code_refusal(&state, retry)),
    };
    let built = async {
        let decision = match (w.input.decision.as_str(), w.input.confirm_other_address) {
            ("approve", Some(true)) => DeviceDecision::ApproveOtherAddress,
            ("approve", Some(false) | None) => DeviceDecision::Approve,
            ("deny", _) => DeviceDecision::Deny,
            _ => return Err(field_invalid("decision", "unknown_value")),
        };
        let decided = hosting(&state)?
            .decide_device_authorization(
                &w.proof,
                &write_req(&w.ctx, w.credential_id),
                peer,
                &w.input.user_code,
                decision,
            )
            .await?;
        let state_name = match decision {
            DeviceDecision::Approve | DeviceDecision::ApproveOtherAddress => "approved",
            DeviceDecision::Deny => "denied",
        };
        tracing::info!(
            target: "forge_web::devices",
            request_id = %w.ctx.request_id,
            authorization = decided.authorization_id,
            decision = state_name,
            address_differs = decided.ip_mismatch,
            "forge.device.decided"
        );
        json(DecidedBody {
            state: state_name.to_owned(),
            address_differs: decided.ip_mismatch,
        })
    }
    .await;
    settle_code_slot(&state, person, slot, &built);
    respond(&w.ctx, StatusCode::OK, built)
}

fn code_refusal(state: &AppState, retry: u64) -> (ForgeError, Option<u64>) {
    (
        state
            .device_code_failures
            .refused(retry)
            .with_context("reason", "user_code_failures"),
        Some(retry),
    )
}

/// Every `user_code` lookup reserves a slot of `person`'s failure budget
/// before it runs (atomic: concurrent guesses cannot all pass); only an
/// unknown or used-up code (`FG-AUTH-0033`) keeps it, anything else gives
/// it back.
fn settle_code_slot<T>(
    state: &AppState,
    person: UserId,
    slot: Instant,
    outcome: &Result<T, ForgeError>,
) {
    let guessed_wrong = matches!(outcome, Err(e) if e.code() == ErrorCode::DeviceCodeInvalid);
    if !guessed_wrong {
        state.device_code_failures.refund(person, slot);
    }
}

/// `POST …/loopback` → `200` with the redirect URL (the page navigates
/// there; never another host than the loopback).
pub async fn loopback(
    state: AppState,
    request: Dispatched<TokenOwnerCtx, LoopbackBody>,
) -> Response {
    let peer = request
        .client(&state.trusted_proxies)
        .and_then(ClientAddr::known);
    let w = request.into_write();
    let built = async {
        let host = match w.input.redirect_host.as_deref() {
            None => LoopbackHost::V4,
            Some(h) => LoopbackHost::parse(h)
                .ok_or_else(|| field_invalid("redirect_host", "not_loopback"))?,
        };
        if !forge_core::device_code::is_state(&w.input.state) {
            return Err(field_invalid("state", "invalid"));
        }
        let approved = hosting(&state)?
            .approve_loopback(
                &w.proof,
                &write_req(&w.ctx, w.credential_id),
                peer,
                &LoopbackRequest {
                    client_name: w.input.client_name.clone(), // clone: the body stays with the request
                    code_challenge: w.input.code_challenge.clone(),
                    redirect_host: host,
                    redirect_port: w.input.redirect_port,
                },
            )
            .await?;
        let url = loopback_redirect(
            approved.redirect_host,
            approved.redirect_port,
            &approved.code,
            &w.input.state,
        )
        .ok_or_else(|| field_invalid("state", "invalid"))?;
        tracing::info!(
            target: "forge_web::devices",
            request_id = %w.ctx.request_id,
            authorization = approved.authorization_id,
            redirect_port = approved.redirect_port,
            "forge.device.loopback_approved"
        );
        json(RedirectBody { redirect_url: url })
    }
    .await;
    respond(&w.ctx, StatusCode::OK, built)
}

/// `GET /api/v1/user/devices` → `200`.
pub async fn list(state: AppState, request: Dispatched<TokenOwnerCtx>) -> Response {
    let w = request.into_write();
    let built = async {
        let devices = bounded(&state, "device_list", hosting(&state)?.devices(&w.proof)).await?;
        json(DeviceList {
            items: devices.iter().map(device_body).collect(),
        })
    }
    .await;
    respond(&w.ctx, StatusCode::OK, built)
}

/// `DELETE /api/v1/user/devices/{id}`: the device and its owner.
pub struct DeviceToRevoke;

impl Loader<AppState> for DeviceToRevoke {
    type Ctx = DeviceCtx;
    fn load<'a>(
        &'a self,
        state: &'a AppState,
        parts: &'a Parts,
        _: Option<UserId>,
    ) -> LoadFuture<'a, DeviceCtx> {
        Box::pin(async move {
            let id = parts
                .uri
                .path()
                .strip_prefix(PREFIX)
                .filter(|rest| !rest.contains('/'))
                .and_then(parse_positive_id)
                .ok_or_else(|| param_invalid("id", "not_positive_decimal"))?;
            let hosting = hosting(state)?;
            Ok(
                match bounded(state, "device_owner_load", hosting.device_owner(id)).await? {
                    Some(owner) => found(DeviceCtx::new(id, owner)),
                    None => absent(),
                },
            )
        })
    }
}

/// `DELETE /api/v1/user/devices/{id}` → `204` (also when already revoked).
pub async fn revoke(state: AppState, request: Dispatched<DeviceCtx>) -> Response {
    let w = request.into_write();
    let done = async {
        let outcome = hosting(&state)?
            .revoke_device(&w.proof, &write_req(&w.ctx, w.credential_id))
            .await?;
        tracing::info!(
            target: "forge_web::devices",
            request_id = %w.ctx.request_id,
            device_id = *w.proof.id(),
            outcome = ?outcome,
            "forge.device.revoked"
        );
        Ok::<(), ForgeError>(())
    }
    .await;
    match done {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => w.ctx.fail(e).into_response(),
    }
}

/// `POST /api/v1/user/device-token/rotate`: the presented token and its
/// owner. A session presents no token: its ctx names token `0` (never a
/// row) so that `authorize()` refuses it (`Forbidden
/// reason=token_required`, the matrix row) before anything is read.
pub struct PresentedToken;

impl Loader<AppState> for PresentedToken {
    type Ctx = TokenCtx;
    fn load<'a>(
        &'a self,
        _: &'a AppState,
        parts: &'a Parts,
        viewer: Option<UserId>,
    ) -> LoadFuture<'a, TokenCtx> {
        Box::pin(async move {
            let token = parts
                .extensions
                .get::<crate::auth::TokenCredential>()
                .map(|t| t.0);
            Ok(match (viewer, token) {
                (Some(me), Some(token)) => found(TokenCtx::new(token, me)),
                (None, _) => absent_because(WITHOUT_USER),
                (Some(me), None) => found(TokenCtx::new(0, me)),
            })
        })
    }
}

/// `POST /api/v1/user/device-token/rotate` → `201` with the new token.
pub async fn rotate(state: AppState, request: Dispatched<TokenCtx>) -> Response {
    let w = request.into_write();
    let built = async {
        let issued = hosting(&state)?
            .rotate_device_token(&w.proof, &write_req(&w.ctx, w.credential_id))
            .await?;
        tracing::info!(
            target: "forge_web::devices",
            request_id = %w.ctx.request_id,
            replaces = *w.proof.id(),
            token_id = issued.token_id,
            "forge.device.rotated"
        );
        json(token_body(&issued))
    }
    .await;
    respond(&w.ctx, StatusCode::CREATED, built)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_device_tokens_debug_never_shows_the_secret() {
        let body = DeviceTokenBody {
            id: 1,
            public_id: "00000000000000a1".to_owned(),
            expires_at: "2027-01-01T00:00:00Z".to_owned(),
            token: "fgp_00000000000000a1_c2VjcmV0LXNlY3JldA".to_owned(),
        };
        let printed = format!("{body:?}");
        assert!(!printed.contains("c2VjcmV0"), "{printed}");
    }

    #[test]
    fn the_token_body_is_tagged_by_grant_type() {
        let poll: TokenBody =
            serde_json::from_str(r#"{"grant_type":"device_code","device_code":"fgd_x"}"#)
                .expect("poll");
        assert!(matches!(poll, TokenBody::DeviceCode { .. }));
        assert!(serde_json::from_str::<TokenBody>(
            r#"{"grant_type":"device_code","device_code":"x","extra":1}"#
        )
        .is_err());
        assert!(serde_json::from_str::<TokenBody>(r#"{"grant_type":"password"}"#).is_err());
    }

    #[test]
    fn an_address_is_the_same_only_when_both_are_known_and_equal() {
        let ip = |s: &str| s.parse::<std::net::IpAddr>().ok();
        assert!(differs(Some("192.0.2.3"), ip("192.0.2.4")));
        assert!(!differs(Some("192.0.2.3"), ip("::ffff:192.0.2.3")));
        assert!(differs(None, ip("192.0.2.4")));
        assert!(differs(Some("192.0.2.3"), None));
    }
}
