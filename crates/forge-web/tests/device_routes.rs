#![allow(clippy::expect_used, clippy::panic)] // tests may fail loudly (rust/testing.md)
//! Plan 24 P2 (ADR-0044): the PC connection routes through the product
//! router against the development database (ADR-0011): the loopback
//! consent and exchange, the device-code start / approve / poll with the
//! second confirmation, the per-address limit, the session-only approval,
//! one's own PCs and the presented token's rotation. Sessions are inserted
//! as request extensions; tokens go through the real authenticator.
//! Addresses are RFC 5737 documentation addresses. Synthetic data only.

use std::net::{IpAddr, Ipv4Addr};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use forge_auth::{Credential, Principal};
use forge_core::{RequestId, UserId};
use forge_db::change::{Actor, ChangeContext};
use forge_db::test_support::FreshDb;
use forge_db::users::{self, NewUser};
use forge_db::Db;
use forge_hosting::Hosting;
use forge_web::server::PeerAddr;
use forge_web::{AppConfig, AppState, Lookups};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::sync::Arc;
use tower::ServiceExt;

const PC: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 3));
const BROWSER: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 4));
// RFC 7636 Appendix B.
const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";

fn router(db: &Db) -> axum::Router {
    let state = AppState::new(
        "test",
        Vec::new(),
        Arc::new(db.clone()),
        Lookups {
            namespaces: Arc::new(db.clone()),
            projects: Arc::new(db.clone()),
        },
    )
    .with_hosting(Hosting::new(db.clone()));
    forge_web::app(state, AppConfig::default()).expect("router")
}

async fn user(t: &FreshDb, name: &str) -> UserId {
    let ctx = ChangeContext::new(
        Actor::System,
        RequestId::parse(&format!("req-user-{name}")).expect("id"),
    );
    users::create(
        &t.db,
        &ctx,
        &NewUser::human(name, "Synthetic", &format!("{name}@example.test")),
    )
    .await
    .expect("user")
    .user_id
}

fn session(user: UserId) -> Principal {
    Principal::authenticated(
        user,
        false,
        true,
        Credential::Session,
        forge_auth::AccountKind::Human,
    )
}

#[derive(Default)]
struct Call<'a> {
    who: Option<Principal>,
    bearer: Option<&'a str>,
    peer: Option<IpAddr>,
    origin: Option<&'a str>,
    body: Option<Value>,
}

struct Answer {
    status: StatusCode,
    json: Value,
    retry_after: bool,
}

impl Answer {
    fn code(&self) -> &str {
        self.json["error_code"].as_str().unwrap_or("")
    }
}

async fn call(router: &axum::Router, method: &str, uri: &str, c: Call<'_>) -> Answer {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(token) = c.bearer {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    if let Some(origin) = c.origin {
        builder = builder.header("origin", origin);
    }
    let mut req = match c.body {
        Some(b) => builder
            .header("content-type", "application/json")
            .body(Body::from(b.to_string())),
        None => builder.body(Body::empty()),
    }
    .expect("request");
    if let Some(who) = c.who {
        req.extensions_mut().insert(who);
    }
    if let Some(peer) = c.peer {
        req.extensions_mut().insert(PeerAddr(peer));
    }
    let res = router.clone().oneshot(req).await.expect("infallible");
    let status = res.status();
    let retry_after = res.headers().contains_key("retry-after");
    let raw = res.into_body().collect().await.expect("body").to_bytes();
    Answer {
        status,
        json: serde_json::from_slice(&raw).unwrap_or(Value::Null),
        retry_after,
    }
}

fn code_of(url: &str) -> String {
    url.split("code=")
        .nth(1)
        .and_then(|rest| rest.split('&').next())
        .expect("code in the redirect")
        .to_owned()
}

#[tokio::test]
async fn a_pc_connects_through_the_loopback_consent_once() {
    let t = FreshDb::migrated().await;
    let r = router(&t.db);
    let alice = user(&t, "alice").await;
    let consent = json!({
        "client_name": "laptop-07",
        "code_challenge": CHALLENGE,
        "redirect_port": 53_700,
        "state": "st-1",
    });
    let approved = call(
        &r,
        "POST",
        "/api/v1/user/device-connections/loopback",
        Call {
            who: Some(session(alice)),
            peer: Some(PC),
            body: Some(consent.clone()),
            ..Call::default()
        },
    )
    .await;
    assert_eq!(approved.status, StatusCode::OK, "{}", approved.json);
    let url = approved.json["redirect_url"].as_str().expect("url");
    assert!(
        url.starts_with("http://127.0.0.1:53700/callback?code=fga_"),
        "{url}"
    );
    assert!(url.ends_with("&state=st-1"), "{url}");
    let exchange = json!({
        "grant_type": "loopback",
        "code": code_of(url),
        "code_verifier": VERIFIER,
        "redirect_host": "127.0.0.1",
        "redirect_port": 53_700,
    });
    let got = call(
        &r,
        "POST",
        "/api/v1/device-connections/token",
        Call {
            peer: Some(PC),
            body: Some(exchange.clone()),
            ..Call::default()
        },
    )
    .await;
    assert_eq!(got.status, StatusCode::OK, "{}", got.json);
    assert_eq!(got.json["status"], "connected");
    let personal = got.json["connection"]["personal"]["token"]
        .as_str()
        .expect("personal token");
    assert!(got.json["connection"]["agent"]["token"].is_string());
    // Once.
    let again = call(
        &r,
        "POST",
        "/api/v1/device-connections/token",
        Call {
            peer: Some(PC),
            body: Some(exchange),
            ..Call::default()
        },
    )
    .await;
    assert_eq!(again.status, StatusCode::BAD_REQUEST);
    assert_eq!(again.code(), "FG-AUTH-0033");

    // A token never consents (sessions only), even the PC's own.
    let by_token = call(
        &r,
        "POST",
        "/api/v1/user/device-connections/loopback",
        Call {
            bearer: Some(personal),
            peer: Some(PC),
            body: Some(consent),
            ..Call::default()
        },
    )
    .await;
    assert_eq!(by_token.status, StatusCode::FORBIDDEN, "{}", by_token.json);
    assert_eq!(by_token.code(), "FG-AUTH-0002");

    // The PC is listed; another user's PC is not found; its owner
    // disconnects it and its tokens stop.
    let listed = call(
        &r,
        "GET",
        "/api/v1/user/devices",
        Call {
            who: Some(session(alice)),
            ..Call::default()
        },
    )
    .await;
    assert_eq!(listed.status, StatusCode::OK);
    let device = listed.json["items"][0]["id"].as_i64().expect("device id");
    assert_eq!(listed.json["items"][0]["name"], "laptop-07");
    let bob = user(&t, "bob").await;
    let foreign = call(
        &r,
        "DELETE",
        &format!("/api/v1/user/devices/{device}"),
        Call {
            who: Some(session(bob)),
            ..Call::default()
        },
    )
    .await;
    assert_eq!(foreign.status, StatusCode::NOT_FOUND);
    let gone = call(
        &r,
        "DELETE",
        &format!("/api/v1/user/devices/{device}"),
        Call {
            who: Some(session(alice)),
            ..Call::default()
        },
    )
    .await;
    assert_eq!(gone.status, StatusCode::NO_CONTENT);
    let refused = call(
        &r,
        "GET",
        "/api/v1/user/devices",
        Call {
            bearer: Some(personal),
            ..Call::default()
        },
    )
    .await;
    assert_eq!(refused.status, StatusCode::UNAUTHORIZED);
    t.drop_now().await;
}

#[tokio::test]
async fn a_device_code_from_elsewhere_needs_the_second_confirmation() {
    let t = FreshDb::migrated().await;
    let r = router(&t.db);
    let alice = user(&t, "alice").await;
    let started = call(
        &r,
        "POST",
        "/api/v1/device-connections",
        Call {
            peer: Some(PC),
            body: Some(json!({ "client_name": "build-pc-01" })),
            ..Call::default()
        },
    )
    .await;
    assert_eq!(started.status, StatusCode::OK, "{}", started.json);
    let user_code = started.json["user_code"].as_str().expect("user code");
    let device_code = started.json["device_code"].as_str().expect("device code");
    assert_eq!(started.json["interval"], 5);
    let poll = json!({ "grant_type": "device_code", "device_code": device_code });
    let first = call(
        &r,
        "POST",
        "/api/v1/device-connections/token",
        Call {
            peer: Some(PC),
            body: Some(poll.clone()),
            ..Call::default()
        },
    )
    .await;
    assert_eq!(first.json["status"], "authorization_pending");

    // The approval page: the browser is elsewhere.
    let pending = call(
        &r,
        "GET",
        &format!("/api/v1/user/device-connections/pending?user_code={user_code}"),
        Call {
            who: Some(session(alice)),
            peer: Some(BROWSER),
            ..Call::default()
        },
    )
    .await;
    assert_eq!(pending.status, StatusCode::OK, "{}", pending.json);
    assert_eq!(pending.json["client_name"], "build-pc-01");
    assert_eq!(pending.json["requested_ip"], "192.0.2.3");
    assert_eq!(pending.json["address_differs"], true);
    let decide = |confirm: Option<bool>| {
        let mut body = json!({ "user_code": user_code, "decision": "approve" });
        if let Some(c) = confirm {
            body["confirm_other_address"] = json!(c);
        }
        Call {
            who: Some(session(alice)),
            peer: Some(BROWSER),
            body: Some(body),
            ..Call::default()
        }
    };
    let unconfirmed = call(
        &r,
        "POST",
        "/api/v1/user/device-connections/decide",
        decide(None),
    )
    .await;
    assert_eq!(unconfirmed.status, StatusCode::CONFLICT);
    assert_eq!(unconfirmed.code(), "FG-AUTH-0036");
    let confirmed = call(
        &r,
        "POST",
        "/api/v1/user/device-connections/decide",
        decide(Some(true)),
    )
    .await;
    assert_eq!(confirmed.status, StatusCode::OK, "{}", confirmed.json);
    assert_eq!(confirmed.json["state"], "approved");
    assert_eq!(confirmed.json["address_differs"], true);
    // A state-changing request from another site is refused before
    // anything (the browser check of crate::csrf).
    let cross_site = call(
        &r,
        "POST",
        "/api/v1/user/device-connections/decide",
        Call {
            origin: Some("https://evil.example"),
            ..decide(Some(true))
        },
    )
    .await;
    assert_eq!(cross_site.status, StatusCode::FORBIDDEN);
    assert_eq!(cross_site.code(), "FG-AUTH-0016");
    t.drop_now().await;
}

#[tokio::test]
async fn anonymous_starts_are_limited_per_address() {
    let t = FreshDb::migrated().await;
    let r = router(&t.db);
    let start = |peer| Call {
        peer: Some(peer),
        body: Some(json!({ "client_name": "pc" })),
        ..Call::default()
    };
    for i in 0..20 {
        let ok = call(&r, "POST", "/api/v1/device-connections", start(PC)).await;
        assert_eq!(ok.status, StatusCode::OK, "start {i}: {}", ok.json);
    }
    let over = call(&r, "POST", "/api/v1/device-connections", start(PC)).await;
    assert_eq!(over.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(over.code(), "FG-WEB-0010");
    assert!(over.retry_after);
    // Another address is counted apart.
    let other = call(&r, "POST", "/api/v1/device-connections", start(BROWSER)).await;
    assert_eq!(other.status, StatusCode::OK);
    t.drop_now().await;
}

#[tokio::test]
async fn only_the_presented_device_token_is_rotated() {
    let t = FreshDb::migrated().await;
    let r = router(&t.db);
    let alice = user(&t, "alice").await;
    let approved = call(
        &r,
        "POST",
        "/api/v1/user/device-connections/loopback",
        Call {
            who: Some(session(alice)),
            peer: Some(PC),
            body: Some(json!({
                "client_name": "laptop-08",
                "code_challenge": CHALLENGE,
                "redirect_port": 53_701,
                "state": "s",
            })),
            ..Call::default()
        },
    )
    .await;
    let url = approved.json["redirect_url"].as_str().expect("url");
    let got = call(
        &r,
        "POST",
        "/api/v1/device-connections/token",
        Call {
            peer: Some(PC),
            body: Some(json!({
                "grant_type": "loopback",
                "code": code_of(url),
                "code_verifier": VERIFIER,
                "redirect_host": "127.0.0.1",
                "redirect_port": 53_701,
            })),
            ..Call::default()
        },
    )
    .await;
    let agent = got.json["connection"]["agent"]["token"]
        .as_str()
        .expect("agent token");
    // 90 days left: the route reaches the rotation rules.
    let early = call(
        &r,
        "POST",
        "/api/v1/user/device-token/rotate",
        Call {
            bearer: Some(agent),
            ..Call::default()
        },
    )
    .await;
    assert_eq!(early.status, StatusCode::CONFLICT, "{}", early.json);
    assert_eq!(early.code(), "FG-AUTH-0034");
    // A session presents no token: nothing to rotate.
    let by_session = call(
        &r,
        "POST",
        "/api/v1/user/device-token/rotate",
        Call {
            who: Some(session(alice)),
            ..Call::default()
        },
    )
    .await;
    assert_eq!(by_session.status, StatusCode::NOT_FOUND);
    t.drop_now().await;
}
