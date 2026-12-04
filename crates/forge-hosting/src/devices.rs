//! Connecting a PC (plan 24 P1, ADR-0044): the domain commands over
//! `forge_db::devices`. The routes, their own actions and permission-matrix
//! rows come with P2; until then each command takes the proof of the
//! decision it already is:
//!
//! - approving a PC in the browser — the loopback flow's 「接続する」
//!   (primary) or the device code's approve / deny (fallback) — and reading the pending authorization for
//!   the approval page) is creating device tokens for oneself:
//!   `TokenCreate` on the owner with exactly [`DEVICE_SCOPES`] — a session's
//!   only, one's own, never `admin` (`authorize()`);
//! - the owner's PCs are a view of their tokens: `TokenList`;
//! - disconnecting a PC is revoking its tokens: `TokenRevoke` on one of the
//!   PC's tokens (the loader picks it), and the command revokes that
//!   token's PC;
//! - starting and polling are the PC's, anonymous (P2 makes them public
//!   actions); a rotation is decided by its own action `DeviceTokenRotate`
//!   (a token only, one's own; the command rotates exactly the request's
//!   token).

use std::net::IpAddr;

use forge_auth::{Action, Authorized, Credential, TokenCtx, TokenOwnerCtx, TokenRequestCtx};
use forge_core::device_code;
use forge_core::UserId;
use forge_db::change::{Actor, ChangeContext};
use forge_db::devices;
use forge_errors::{ErrorCode, ForgeError};

use crate::{caller, change_context, require, Hosting, WriteRequest};

pub use forge_core::device_code::{loopback_redirect, LoopbackHost};
pub use forge_db::devices::{
    Connected, Decided, Decision as DeviceDecision, DeviceInfo, LoopbackApproved, LoopbackRequest,
    PendingAuthorization, Poll, RevokeOutcome as DeviceRevokeOutcome, Started,
    AUTHORIZATION_LIFETIME, DEVICE_SCOPES, DEVICE_TOKEN_EXPIRY, LOOPBACK_LIFETIME, POLL_INTERVAL,
    ROTATION_WINDOW,
};
pub use forge_db::tokens::Issued as IssuedDeviceToken;

/// The proof's scopes are the device tokens' (any other set was decided
/// for another request: a programming error, never a pass).
fn require_device_scopes(proof: &Authorized<TokenRequestCtx>) -> Result<(), ForgeError> {
    let scopes = proof.ctx().scopes();
    let same =
        scopes.len() == DEVICE_SCOPES.len() && DEVICE_SCOPES.iter().all(|s| scopes.contains(s));
    if same {
        return Ok(());
    }
    Err(ForgeError::new(ErrorCode::Internal)
        .with_context("reason", "proof_scope_mismatch")
        .with_context("action", proof.action().name()))
}

fn user_code(raw: &str) -> Result<device_code::UserCode, ForgeError> {
    device_code::parse_user_code(raw).map_err(|_| {
        ForgeError::new(ErrorCode::DeviceCodeInvalid).with_context("reason", "malformed_user_code")
    })
}

/// The PC's anonymous request context.
fn anonymous(request: &WriteRequest, source_ip: Option<IpAddr>) -> ChangeContext {
    let mut ctx = ChangeContext::new(Actor::Anonymous, request.request_id.clone());
    ctx.source_ip = source_ip;
    ctx
}

impl Hosting {
    /// A PC starts an authorization (anonymous; `source_ip` is the PC's
    /// address, shown on the approval page).
    pub async fn start_device_authorization(
        &self,
        request: &WriteRequest,
        source_ip: Option<IpAddr>,
        client_name: &str,
    ) -> Result<Started, ForgeError> {
        devices::start(&self.db, &anonymous(request, source_ip), client_name).await
    }

    /// The PC polls with its device code (anonymous). A malformed code is
    /// `FG-AUTH-0033 reason=malformed_device_code`.
    pub async fn poll_device_authorization(
        &self,
        request: &WriteRequest,
        source_ip: Option<IpAddr>,
        device_code: &str,
    ) -> Result<Poll, ForgeError> {
        let code = device_code::parse_device_code(device_code).map_err(|_| {
            ForgeError::new(ErrorCode::DeviceCodeInvalid)
                .with_context("reason", "malformed_device_code")
        })?;
        devices::poll(&self.db, &anonymous(request, source_ip), &code).await
    }

    /// The loopback flow (primary): the person pressed 「接続する」 on
    /// `/-/connect` (`TokenCreate` with the device scopes: a session's,
    /// one's own). The answer's code goes only into
    /// `forge_core::device_code::loopback_redirect`.
    pub async fn approve_loopback(
        &self,
        proof: &Authorized<TokenRequestCtx>,
        request: &WriteRequest,
        source_ip: Option<IpAddr>,
        loopback: &LoopbackRequest,
    ) -> Result<LoopbackApproved, ForgeError> {
        require(proof.action(), Action::TokenCreate)?;
        require_device_scopes(proof)?;
        let user = caller(proof)?;
        let mut ctx = change_context(request, proof.principal(), user);
        ctx.source_ip = source_ip;
        devices::approve_loopback(&self.db, &ctx, *proof.id(), loopback).await
    }

    /// gstn exchanges the redirected code, its PKCE verifier and the port
    /// it listened on (anonymous). A malformed code is `FG-AUTH-0033
    /// reason=malformed_code`.
    pub async fn exchange_loopback_code(
        &self,
        request: &WriteRequest,
        source_ip: Option<IpAddr>,
        code: &str,
        code_verifier: &str,
        redirect_host: LoopbackHost,
        redirect_port: u16,
    ) -> Result<Connected, ForgeError> {
        let code = device_code::parse_auth_code(code).map_err(|_| {
            ForgeError::new(ErrorCode::DeviceCodeInvalid).with_context("reason", "malformed_code")
        })?;
        devices::exchange(
            &self.db,
            &anonymous(request, source_ip),
            &code,
            code_verifier,
            redirect_host,
            redirect_port,
        )
        .await
    }

    /// The pending authorization the typed `code` names, for the approval
    /// page (`TokenCreate` with the device scopes; `None`: none pending).
    pub async fn pending_device_authorization(
        &self,
        proof: &Authorized<TokenRequestCtx>,
        code: &str,
    ) -> Result<Option<PendingAuthorization>, ForgeError> {
        require(proof.action(), Action::TokenCreate)?;
        require_device_scopes(proof)?;
        devices::pending(&self.db, &user_code(code)?).await
    }

    /// Approve or deny the PC the typed `code` names, as the proof's owner
    /// (`TokenCreate` with the device scopes: a session's, one's own).
    /// `source_ip` is the browser's address (the IP mismatch warning).
    pub async fn decide_device_authorization(
        &self,
        proof: &Authorized<TokenRequestCtx>,
        request: &WriteRequest,
        source_ip: Option<IpAddr>,
        code: &str,
        decision: DeviceDecision,
    ) -> Result<Decided, ForgeError> {
        require(proof.action(), Action::TokenCreate)?;
        require_device_scopes(proof)?;
        let user = caller(proof)?;
        let code = user_code(code)?;
        let mut ctx = change_context(request, proof.principal(), user);
        ctx.source_ip = source_ip;
        devices::decide(&self.db, &ctx, *proof.id(), &code, decision).await
    }

    /// The proof's owner's PCs (`TokenList`), newest first.
    pub async fn devices(
        &self,
        proof: &Authorized<TokenOwnerCtx>,
    ) -> Result<Vec<DeviceInfo>, ForgeError> {
        require(proof.action(), Action::TokenList)?;
        devices::list(&self.db, *proof.id()).await
    }

    /// The device of token `token_id` and its owner, for the disconnect
    /// route's loader (`None`: absent or not a device token).
    pub async fn device_of_token(
        &self,
        token_id: i64,
    ) -> Result<Option<(i64, UserId)>, ForgeError> {
        devices::device_of_token(&self.db, token_id).await
    }

    /// Disconnect the PC of the proof's token (`TokenRevoke`): the PC and
    /// all its tokens are revoked. A token bound to no PC is not found
    /// (`resource=device`).
    pub async fn revoke_device(
        &self,
        proof: &Authorized<TokenCtx>,
        request: &WriteRequest,
    ) -> Result<DeviceRevokeOutcome, ForgeError> {
        require(proof.action(), Action::TokenRevoke)?;
        let user = caller(proof)?;
        let Some((device_id, owner)) = devices::device_of_token(&self.db, *proof.id()).await?
        else {
            return Err(ForgeError::new(ErrorCode::NotFound)
                .with_context("resource", "device")
                .with_context("reason", "absent"));
        };
        // A token's owner never changes, so the proof's owner is the PC's.
        if owner != proof.ctx().owner() {
            return Err(ForgeError::new(ErrorCode::Internal)
                .with_context("reason", "device_owner_mismatch")
                .with_context("device_id", device_id));
        }
        devices::revoke(
            &self.db,
            &change_context(request, proof.principal(), user),
            device_id,
        )
        .await
    }

    /// Replace the presented device token (`DeviceTokenRotate`, ADR-0044
    /// §5, ADR-0019 Amendment 2026-12-04). The proof's token must be the
    /// token the request authenticated with (the loader builds it from
    /// that credential; anything else is `FG-SYS-0001
    /// reason=rotation_not_presented_token`), and forge-db refuses a token
    /// whose owner is not the caller (`FG-AUTH-0034 reason=owner_mismatch`).
    pub async fn rotate_device_token(
        &self,
        proof: &Authorized<TokenCtx>,
        request: &WriteRequest,
    ) -> Result<IssuedDeviceToken, ForgeError> {
        require(proof.action(), Action::DeviceTokenRotate)?;
        let user = caller(proof)?;
        let token_id = *proof.id();
        if !matches!(proof.principal().credential(), Credential::Token(_))
            || request.credential_id != Some(token_id)
        {
            return Err(ForgeError::new(ErrorCode::Internal)
                .with_context("reason", "rotation_not_presented_token")
                .with_context("token_id", token_id));
        }
        devices::rotate(
            &self.db,
            &change_context(request, proof.principal(), user),
            token_id,
            user,
        )
        .await
    }
}
