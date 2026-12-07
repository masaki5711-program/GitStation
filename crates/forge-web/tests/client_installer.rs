#![allow(clippy::expect_used, clippy::panic)] // tests may fail loudly (rust/testing.md)
//! The one-line installer of `gstn` (`ClientInstallerRead`, ADR-0042):
//! `GET /-/gstn/install.ps1` and `GET /-/gstn/install.sh` through the
//! product router. Public (anonymous, a disabled account, any token: the
//! same body), `text/plain; charset=utf-8`, the configured base URL written
//! in, no secret; without a base URL `500 FG-WEB-0014`; acting for a person
//! is refused; the binary list the script fetches is public too (ADR-0042
//! amendment 2026-12-07: no token, `gstn setup` signs in).

use std::net::IpAddr;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use forge_core::authenticator::{AuthFuture, Authenticator, TokenIdentity};
use forge_core::namespace_resolver::LookupFuture;
use forge_core::{LookupPath, ProjectId, ProjectRecord, RequestId, Resolution, Scope, UserId};
use forge_errors::{ErrorCode, ForgeError};
use forge_web::routes::installer::{PLACEHOLDER, PS1, SH};
use forge_web::server::PeerAddr;
use forge_web::{AppConfig, AppState, Lookups};
use http_body_util::BodyExt;
use serde_json::Value;
use tower::ServiceExt;

const BASE: &str = "https://git.example.internal";
const HUMAN: &str =
    "fgp_00000000000000b1_1111111111111111111111111111111111111111111111111111111111111111";

struct Fake;

impl Authenticator for Fake {
    fn authenticate<'a>(&'a self, _: &'a RequestId, presented: &'a str) -> AuthFuture<'a> {
        let result = match presented {
            HUMAN => Ok(TokenIdentity {
                token_id: 10,
                user_id: UserId::new(1),
                username: "user1".into(),
                display_name: "Synthetic User 1".into(),
                is_admin: false,
                scopes: vec![Scope::ReadRepository],
                is_agent: false,
                kind: forge_core::UserKind::Human,
            }),
            _ => Err(ForgeError::new(ErrorCode::Unauthenticated).with_context("reason", "unknown")),
        };
        Box::pin(async move { result })
    }
}

struct NoLookups;

impl forge_core::NamespaceResolver for NoLookups {
    fn resolve<'a>(&'a self, _: &'a LookupPath, _: Option<UserId>) -> LookupFuture<'a, Resolution> {
        Box::pin(async { Ok(Resolution::Absent) })
    }
}

impl forge_core::ProjectAccessLoader for NoLookups {
    fn load_project<'a>(
        &'a self,
        _: ProjectId,
        _: Option<UserId>,
    ) -> LookupFuture<'a, Option<ProjectRecord>> {
        Box::pin(async { Ok(None) })
    }
}

struct Got {
    status: StatusCode,
    headers: axum::http::HeaderMap,
    body: String,
}

impl Got {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }
    fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
    }
}

async fn get(origin: Option<&str>, headers: &[(&str, &str)], path: &str) -> Got {
    let lookups = Lookups {
        namespaces: Arc::new(NoLookups),
        projects: Arc::new(NoLookups),
    };
    let mut state = AppState::new("test", Vec::new(), Arc::new(Fake), lookups);
    if let Some(o) = origin {
        state = state.with_web_origin(o);
    }
    let app = forge_web::app(state, AppConfig::default()).expect("router");
    let mut req = Request::get(path);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let mut req = req.body(Body::empty()).expect("request");
    // The socket peer `forge serve` sets (the download counts per client).
    req.extensions_mut()
        .insert(PeerAddr(IpAddr::from([192, 0, 2, 10])));
    let res = app.oneshot(req).await.expect("infallible");
    let status = res.status();
    let headers = res.headers().clone();
    let bytes = res.into_body().collect().await.expect("body").to_bytes();
    Got {
        status,
        headers,
        body: String::from_utf8(bytes.to_vec()).expect("utf-8"),
    }
}

#[tokio::test]
async fn both_scripts_are_served_anonymously_with_the_base_url_and_no_secret() {
    for path in [PS1, SH] {
        let got = get(Some(BASE), &[], path).await;
        assert_eq!(got.status, StatusCode::OK, "{path}: {}", got.body);
        assert_eq!(got.header("content-type"), "text/plain; charset=utf-8");
        assert_eq!(got.header("cache-control"), "no-store");
        assert_eq!(got.header("x-content-type-options"), "nosniff");
        assert!(got.body.contains(&format!("{BASE}/-/gstn/")), "{path}");
        assert!(!got.body.contains(PLACEHOLDER), "{path}");
        // No secret: no token, no key material, no internal path.
        assert!(!got.body.contains("fgp_0"), "{path}");
        assert!(!got.body.contains("PRIVATE KEY"), "{path}");
        assert!(!got.body.contains("forge.toml"), "{path}");
    }
}

#[tokio::test]
async fn the_body_is_the_same_for_every_caller() {
    for path in [PS1, SH] {
        let anon = get(Some(BASE), &[], path).await;
        let bearer = format!("Bearer {HUMAN}");
        let signed = get(Some(BASE), &[("authorization", &bearer)], path).await;
        assert_eq!(signed.status, StatusCode::OK, "{path}");
        assert_eq!(anon.body, signed.body, "{path}");
    }
}

#[tokio::test]
async fn a_plain_http_base_url_is_written_in_for_the_allow_http_branch() {
    let got = get(Some("http://10.0.0.5:3306"), &[], SH).await;
    assert_eq!(got.status, StatusCode::OK);
    assert!(got.body.contains("GSTN_BASE='http://10.0.0.5:3306'"));
    let got = get(Some("http://10.0.0.5:3306"), &[], PS1).await;
    assert!(got.body.contains("$GstnBase = 'http://10.0.0.5:3306'"));
}

#[tokio::test]
async fn without_a_base_url_the_installer_is_fg_web_0014() {
    for path in [PS1, SH] {
        let got = get(None, &[], path).await;
        assert_eq!(got.status, StatusCode::INTERNAL_SERVER_ERROR, "{path}");
        assert_eq!(
            got.json()["error_code"],
            ErrorCode::ClientInstallerUnavailable.id()
        );
        assert!(!got.body.contains(PLACEHOLDER));
    }
}

#[tokio::test]
async fn acting_for_a_person_is_refused_on_the_installer() {
    let got = get(Some(BASE), &[("forge-act-as", "user1")], PS1).await;
    assert_eq!(got.status, StatusCode::FORBIDDEN, "{}", got.body);
    assert_eq!(got.json()["error_code"], ErrorCode::Forbidden.id());
}

#[tokio::test]
async fn the_list_the_script_fetches_is_public_too() {
    // No client directory here: the anonymous caller reaches the handler
    // (FG-WEB-0013 clients_unconfigured), never 401.
    let got = get(Some(BASE), &[], "/api/v1/clients").await;
    assert_ne!(got.status, StatusCode::UNAUTHORIZED, "{}", got.body);
    assert_eq!(
        got.json()["error_code"],
        ErrorCode::ClientDistributionInvalid.id()
    );
}
