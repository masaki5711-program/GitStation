#![allow(clippy::expect_used, clippy::panic)] // tests may fail loudly (rust/testing.md)
//! Plan 24 (ADR-0044 §5): a device token's rotation is decided by its own
//! action and rotates only the token the request authenticated with.

mod common;

use common::*;
use forge_auth::{prove, Action, Credential, Principal, TokenCtx};
use forge_core::{RequestId, UserId};
use forge_db::change::{Actor, ChangeContext};
use forge_db::devices::{self, Connected, Decision, Poll, DEVICE_SCOPES};
use forge_db::test_support::FreshDb;
use forge_errors::ErrorCode;
use forge_hosting::{Hosting, WriteRequest};

fn rid(id: &str) -> RequestId {
    RequestId::parse(id).expect("request id")
}

async fn connect(t: &FreshDb, user: UserId, tag: &str) -> Connected {
    let started = devices::start(
        &t.db,
        &ChangeContext::new(Actor::Anonymous, rid(&format!("req-{tag}-1"))),
        "build-pc-01",
    )
    .await
    .expect("start");
    devices::decide(
        &t.db,
        &ChangeContext::new(Actor::User(user), rid(&format!("req-{tag}-2"))),
        user,
        &started.user_code,
        // No addresses here: an unknown address needs the confirmation.
        Decision::ApproveOtherAddress,
    )
    .await
    .expect("approve");
    match devices::poll(
        &t.db,
        &ChangeContext::new(Actor::Anonymous, rid(&format!("req-{tag}-3"))),
        &started.device_code,
    )
    .await
    .expect("poll")
    {
        Poll::Connected(c) => c,
        other @ (Poll::Pending | Poll::SlowDown | Poll::Denied | Poll::Expired) => {
            panic!("expected the tokens, got {other:?}")
        }
    }
}

fn device_token(user: UserId) -> Principal {
    Principal::authenticated(
        user,
        false,
        true,
        Credential::Token(DEVICE_SCOPES.to_vec()),
        forge_auth::AccountKind::Human,
    )
}

fn presented(id: &str, token_id: i64) -> WriteRequest {
    WriteRequest {
        request_id: rid(id),
        credential_id: Some(token_id),
    }
}

#[tokio::test]
async fn only_the_presented_device_token_rotates_itself() {
    let t = FreshDb::migrated().await;
    let hosting = Hosting::new(t.db.clone());
    let alice = user(&t, "alice", false).await.user_id;
    let bob = user(&t, "bob", false).await.user_id;
    let c = connect(&t, alice, "pc").await;
    let token = c.personal.token_id;
    let ctx = TokenCtx::new(token, alice);

    // A session never rotates a token.
    let err = prove(
        &session(alice, false),
        Action::DeviceTokenRotate,
        ctx.clone(),
    )
    .expect_err("session");
    assert_eq!(err.code(), ErrorCode::Forbidden);
    // Another user's token is not found.
    let err =
        prove(&device_token(bob), Action::DeviceTokenRotate, ctx.clone()).expect_err("foreign");
    assert_eq!(err.code(), ErrorCode::NotFound);

    // The proof's token must be the one the request authenticated with.
    let proof = prove(&device_token(alice), Action::DeviceTokenRotate, ctx).expect("own token");
    let err = hosting
        .rotate_device_token(&proof, &presented("req-rot-1", c.agent.token_id))
        .await
        .expect_err("another credential");
    assert_eq!(err.code(), ErrorCode::Internal);
    assert_eq!(
        err.context()
            .iter()
            .find(|(k, _)| *k == "reason")
            .map(|(_, v)| v.as_str()),
        Some("rotation_not_presented_token")
    );
    // The presented token reaches forge-db's rotation rules (90 days left).
    let err = hosting
        .rotate_device_token(&proof, &presented("req-rot-2", token))
        .await
        .expect_err("too early");
    assert_eq!(err.code(), ErrorCode::DeviceTokenRotationRefused);
    // A proof for another action is refused.
    let revoke = prove(
        &device_token(alice),
        Action::TokenRevoke,
        TokenCtx::new(token, alice),
    )
    .expect("revoke proof");
    let err = hosting
        .rotate_device_token(&revoke, &presented("req-rot-3", token))
        .await
        .expect_err("wrong action");
    assert_eq!(err.code(), ErrorCode::Internal);
    t.drop_now().await;
}
