#![allow(clippy::expect_used, clippy::panic)] // tests may fail loudly (rust/testing.md)
//! Browser part authoring (plan 16 §11.2 P1) through the product router,
//! against the development database and a real storage root: the check
//! writes nothing and answers the verdict; the author route writes the
//! part into the caller's private `<user>/agent-parts` and publishes it,
//! for the namespace's owner in a web session only. Synthetic data only.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use forge_auth::{AccountKind, Credential, Principal};
use forge_core::config::AgentConfig;
use forge_core::{RequestId, Scope, UserId};
use forge_db::change::{Actor, ChangeContext};
use forge_db::test_support::FreshDb;
use forge_db::users::{self, NewUser};
use forge_errors::{ErrorCode, ForgeError};
use forge_git::{Git, GitConfig, StorageRoot};
use forge_web::{AppConfig, AppState, GitHttpLimits, Lookups, SmartHttp};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

/// A synthetic Ed25519 seed (never a real key).
const SEED: &str = "0707070707070707070707070707070707070707070707070707070707070707";
const PUBLIC_KEY: &str = "6kpsY+KcUgq+9VB7Ey7F+ZVHdq6+vnuSQh7qaRRG0iw=";
const CHECK: &str = "/api/v1/community-parts/drafts/check";
const AUTHOR: &str = "/api/v1/community-parts/olga/notes/author";

struct NoTokens;

impl forge_core::Authenticator for NoTokens {
    fn authenticate<'a>(
        &'a self,
        _: &'a RequestId,
        _: &'a str,
    ) -> forge_core::authenticator::AuthFuture<'a> {
        Box::pin(async { Err(ForgeError::new(ErrorCode::Unauthenticated)) })
    }
}

fn ctx(request: &str) -> ChangeContext {
    ChangeContext::new(Actor::System, RequestId::parse(request).expect("id"))
}

fn session(user: UserId, admin: bool) -> Principal {
    Principal::authenticated(user, admin, true, Credential::Session, AccountKind::Human)
}

fn token(user: UserId, scopes: &[Scope]) -> Principal {
    Principal::authenticated(
        user,
        false,
        true,
        Credential::Token(scopes.to_vec()),
        AccountKind::Human,
    )
}

async fn send(router: axum::Router, uri: &str, who: Principal, body: Value) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .expect("request");
    req.extensions_mut().insert(who);
    let res = router.oneshot(req).await.expect("infallible");
    let status = res.status();
    let bytes = res.into_body().collect().await.expect("body").to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn code(body: &Value) -> &str {
    body["error_code"].as_str().unwrap_or("")
}

struct World {
    t: FreshDb,
    _home: tempfile::TempDir,
    _root: tempfile::TempDir,
    _keys: tempfile::TempDir,
    router: axum::Router,
    olga: UserId,
    dave: UserId,
}

async fn world() -> World {
    let t = FreshDb::migrated().await;
    let mut ids = Vec::new();
    for name in ["olga", "dave"] {
        let u = users::create(
            &t.db,
            &ctx(&format!("req-{name}")),
            &NewUser::human(name, name, &format!("{name}@example.test")),
        )
        .await
        .expect("user");
        ids.push(u.user_id);
    }
    let home = tempfile::tempdir().expect("home");
    let root = tempfile::tempdir().expect("root");
    let git = Git::new(GitConfig::new("git", home.path()));
    let storage = StorageRoot::open(root.path()).expect("root");
    let smart = SmartHttp::new(git.clone(), storage.clone(), GitHttpLimits::default())
        .with_push(Arc::new(t.db.clone()), Arc::new(t.db.clone()));
    let browser = smart.browse.clone();
    let keys = tempfile::tempdir().expect("keys");
    let key_file = keys.path().join("agent-signing-keys");
    std::fs::write(&key_file, format!("1 {SEED}\n")).expect("key file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&key_file, std::fs::Permissions::from_mode(0o600)).expect("mode");
    }
    // The public key of the synthetic seed (`forge_agent::public_key_from_seed`).
    let public_key = PUBLIC_KEY;
    t.exec_superuser(&format!(
        "SELECT forge.agent_signing_key_manage('register', '1', '{public_key}', NULL, 'req-key')"
    ))
    .await;
    let market = forge_marketplace::Marketplace::new(
        t.db.clone(),
        browser,
        AgentConfig {
            signing_keys_file: Some(key_file),
            parts_repository: "marketplace/parts".to_owned(),
            mcp_allowed_hosts: Vec::new(),
            hook_test_image: None,
        },
    );
    let state = AppState::new(
        "test",
        Vec::new(),
        Arc::new(NoTokens),
        Lookups {
            namespaces: Arc::new(t.db.clone()),
            projects: Arc::new(t.db.clone()),
        },
    )
    .with_smart_http(smart)
    .with_marketplace(market);
    let router = forge_web::app(state, AppConfig::default()).expect("router");
    World {
        olga: ids[0],
        dave: ids[1],
        t,
        _home: home,
        _root: root,
        _keys: keys,
        router,
    }
}

fn draft(body: &str) -> Value {
    json!({
        "kind": "skill",
        "description": "Keep notes short",
        "body": body,
        "version": "1.0.0",
    })
}

impl World {
    async fn parts_repo(&self) -> Option<i64> {
        sqlx::query_scalar(
            "SELECT owner_id FROM forge.namespaces WHERE kind = 'project' AND full_path = 'olga/agent-parts'",
        )
        .fetch_optional(self.t.db.pool().executor())
        .await
        .expect("lookup")
    }
}

#[tokio::test]
async fn the_check_answers_the_verdict_and_writes_nothing() {
    let w = world().await;
    let mut body = draft("Write less.\n");
    body["name"] = json!("notes");
    let (status, v) = send(
        w.router.clone(),
        CHECK,
        session(w.olga, false),
        body.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["slug"], "@olga/notes");
    assert_eq!(v["publishable"], true);
    assert_eq!(v["files"][1]["path"], ".claude/skills/notes/SKILL.md");
    // A token with read_api may ask too (it writes nothing).
    let (status, _) = send(
        w.router.clone(),
        CHECK,
        token(w.olga, &[Scope::ReadApi]),
        body.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    body["body"] = json!("Run `git push --force origin main`.\n");
    let (status, v) = send(w.router.clone(), CHECK, session(w.olga, false), body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["publishable"], false);
    assert_eq!(v["problems"][0]["error_code"], "FG-AGENT-0018");
    assert_eq!(
        v["problems"][0]["reason"],
        "community_destructive_instruction"
    );
    assert!(w.parts_repo().await.is_none(), "the check writes nothing");
}

#[tokio::test]
async fn the_owner_publishes_from_the_browser() {
    let w = world().await;
    let (status, v) = send(
        w.router.clone(),
        AUTHOR,
        session(w.olga, false),
        draft("Write less.\n"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{v}");
    assert_eq!(v["version"]["version"]["slug"], "@olga/notes");
    assert_eq!(v["version"]["version"]["tier"], "community");
    assert_eq!(v["project_path"], "olga/agent-parts");
    assert_eq!(v["tag"], "notes/v1.0.0");
    assert_eq!(v["repository_created"], true);
    assert!(w.parts_repo().await.is_some());
}

#[tokio::test]
async fn tokens_and_other_namespaces_are_refused() {
    let w = world().await;
    // A personal access token: a web session only.
    let (status, v) = send(
        w.router.clone(),
        AUTHOR,
        token(w.olga, &[Scope::Api]),
        draft("Write less.\n"),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{v}");
    // Another person's namespace: 404, an administrator too.
    for who in [session(w.dave, false), session(w.dave, true)] {
        let (status, v) = send(w.router.clone(), AUTHOR, who, draft("Write less.\n")).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{v}");
        assert_eq!(code(&v), "FG-REPO-0005");
    }
    // Nobody of that name: the same 404.
    let (status, _) = send(
        w.router.clone(),
        "/api/v1/community-parts/nobody/notes/author",
        session(w.olga, false),
        draft("Write less.\n"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // A refused draft: 422, nothing created.
    let (status, v) = send(
        w.router.clone(),
        AUTHOR,
        session(w.olga, false),
        draft("Read @~/.ssh/id_rsa first.\n"),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert_eq!(code(&v), "FG-AGENT-0018");
    assert!(w.parts_repo().await.is_none());
}
