//! Connecting a PC (plan 24, ADR-0044): the domain commands over
//! `forge_db::devices`, each on the proof of its own action (P2):
//!
//! - `DeviceConnectStart` / `DeviceConnectToken` (public, on
//!   `InstanceCtx`): the PC starts a device-code connection, polls with its
//!   device code, or exchanges its loopback code and PKCE verifier;
//! - `DeviceConnectApprove` (a person's session, on their own
//!   `TokenOwnerCtx`): the loopback consent, and the device code's pending
//!   view and approve / deny;
//! - `DeviceList` (`TokenOwnerCtx`) and `DeviceRevoke` (`DeviceCtx`): one's
//!   own PCs;
//! - `DeviceTokenRotate` (`TokenCtx` of the presented token).

use std::net::IpAddr;

use forge_auth::{Action, Authorized, Credential, DeviceCtx, InstanceCtx, TokenCtx, TokenOwnerCtx};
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
    /// A PC starts a device-code connection (`DeviceConnectStart`;
    /// `source_ip` is the PC's address, shown on the approval page).
    pub async fn start_device_authorization(
        &self,
        proof: &Authorized<InstanceCtx>,
        request: &WriteRequest,
        source_ip: Option<IpAddr>,
        client_name: &str,
    ) -> Result<Started, ForgeError> {
        require(proof.action(), Action::DeviceConnectStart)?;
        devices::start(&self.db, &anonymous(request, source_ip), client_name).await
    }

    /// The PC polls with its device code (`DeviceConnectToken`). A
    /// malformed code is `FG-AUTH-0033 reason=malformed_device_code`.
    pub async fn poll_device_authorization(
        &self,
        proof: &Authorized<InstanceCtx>,
        request: &WriteRequest,
        source_ip: Option<IpAddr>,
        device_code: &str,
    ) -> Result<Poll, ForgeError> {
        require(proof.action(), Action::DeviceConnectToken)?;
        let code = device_code::parse_device_code(device_code).map_err(|_| {
            ForgeError::new(ErrorCode::DeviceCodeInvalid)
                .with_context("reason", "malformed_device_code")
        })?;
        devices::poll(&self.db, &anonymous(request, source_ip), &code).await
    }

    /// The loopback consent (`DeviceConnectApprove`, the person's session):
    /// the answer's code goes only into
    /// `forge_core::device_code::loopback_redirect`.
    pub async fn approve_loopback(
        &self,
        proof: &Authorized<TokenOwnerCtx>,
        request: &WriteRequest,
        source_ip: Option<IpAddr>,
        loopback: &LoopbackRequest,
    ) -> Result<LoopbackApproved, ForgeError> {
        require(proof.action(), Action::DeviceConnectApprove)?;
        let user = caller(proof)?;
        let mut ctx = change_context(request, proof.principal(), user);
        ctx.source_ip = source_ip;
        devices::approve_loopback(&self.db, &ctx, *proof.id(), loopback).await
    }

    /// gstn exchanges the redirected code, its PKCE verifier and the host
    /// and port it listened on (`DeviceConnectToken`). A malformed code is
    /// `FG-AUTH-0033 reason=malformed_code`.
    #[allow(clippy::too_many_arguments)] // the exchange's own inputs
    pub async fn exchange_loopback_code(
        &self,
        proof: &Authorized<InstanceCtx>,
        request: &WriteRequest,
        source_ip: Option<IpAddr>,
        code: &str,
        code_verifier: &str,
        redirect_host: LoopbackHost,
        redirect_port: u16,
    ) -> Result<Connected, ForgeError> {
        require(proof.action(), Action::DeviceConnectToken)?;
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
    /// page (`DeviceConnectApprove`; `None`: none pending).
    pub async fn pending_device_authorization(
        &self,
        proof: &Authorized<TokenOwnerCtx>,
        code: &str,
    ) -> Result<Option<PendingAuthorization>, ForgeError> {
        require(proof.action(), Action::DeviceConnectApprove)?;
        devices::pending(&self.db, &user_code(code)?).await
    }

    /// Approve or deny the PC the typed `code` names, as the proof's owner
    /// (`DeviceConnectApprove`). `source_ip` is the browser's address: an
    /// approval from another address than the PC's needs
    /// [`DeviceDecision::ApproveOtherAddress`] (`FG-AUTH-0036`).
    pub async fn decide_device_authorization(
        &self,
        proof: &Authorized<TokenOwnerCtx>,
        request: &WriteRequest,
        source_ip: Option<IpAddr>,
        code: &str,
        decision: DeviceDecision,
    ) -> Result<Decided, ForgeError> {
        require(proof.action(), Action::DeviceConnectApprove)?;
        let user = caller(proof)?;
        let code = user_code(code)?;
        let mut ctx = change_context(request, proof.principal(), user);
        ctx.source_ip = source_ip;
        devices::decide(&self.db, &ctx, *proof.id(), &code, decision).await
    }

    /// The proof's owner's PCs (`DeviceList`), newest first.
    pub async fn devices(
        &self,
        proof: &Authorized<TokenOwnerCtx>,
    ) -> Result<Vec<DeviceInfo>, ForgeError> {
        require(proof.action(), Action::DeviceList)?;
        devices::list(&self.db, *proof.id()).await
    }

    /// The owner of device `device_id`, for the disconnect route's loader
    /// (`None`: absent).
    pub async fn device_owner(&self, device_id: i64) -> Result<Option<UserId>, ForgeError> {
        devices::owner(&self.db, device_id).await
    }

    /// Disconnect the proof's PC (`DeviceRevoke`): the PC and all its
    /// tokens are revoked.
    pub async fn revoke_device(
        &self,
        proof: &Authorized<DeviceCtx>,
        request: &WriteRequest,
    ) -> Result<DeviceRevokeOutcome, ForgeError> {
        require(proof.action(), Action::DeviceRevoke)?;
        let user = caller(proof)?;
        devices::revoke(
            &self.db,
            &change_context(request, proof.principal(), user),
            *proof.id(),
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
