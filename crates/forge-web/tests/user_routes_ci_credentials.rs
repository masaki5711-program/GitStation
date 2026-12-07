#![allow(clippy::expect_used, clippy::panic)] // tests may fail loudly (rust/testing.md)
//! Every `/api/v1/user*` route refuses a runner's and a job's credential
//! with the CI arm's denial (`403 FG-AUTH-0003`, ADR-0029 §1) - never a
//! `500` - and an act-as caller with `act_as_not_allowed` (same code).
//! Runner and job credentials carry no user; the loaders of the caller's
//! own lists used to assume a person and failed with `FG-SYS-0001
//! reason=*_route_without_user` (found in plan 15 MR 6, whose loader was
//! the first to answer `absent_because(..)` instead). Real tokens through
//! the product router and the development database (ADR-0011); synthetic
//! data only.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use forge_auth::Scope;
use forge_core::act_as::ActAsKeys;
use forge_core::config::AgentConfig;
use forge_core::{ObjectId, RefName, RequestId, UserId};
use forge_db::change::{Actor, ChangeContext};
use forge_db::ci_runners::lease;
use forge_db::ci_runners::{register, NewRunner};
use forge_db::groups::{self, NewGroup};
use forge_db::pipelines::{
    self as pipelines, NewCiJob, NewPipeline, PipelineRequest, Planned, Source,
};
use forge_db::projects::{self, NewProject};
use forge_db::test_support::FreshDb;
use forge_db::users::{self, NewUser};
use forge_db::Db;
use forge_git::{Git, GitConfig, StorageRoot};
use forge_hosting::Hosting;
use forge_notify::Settings;
use forge_web::{AppConfig, AppState, GitHttpLimits, Lookups, SmartHttp};
use http_body_util::BodyExt;
use serde_json::Value;
use tower::ServiceExt;

fn router(db: &Db) -> axum::Router {
    let state = AppState::new(
        "test",
        Vec::new(),
        // Runner and job tokens are authenticated by forge-db.
        Arc::new(db.clone()),
        Lookups {
            namespaces: Arc::new(db.clone()),
            projects: Arc::new(db.clone()),
        },
    )
    // The owner lookups of the `{id}` routes need their stores.
    .with_hosting(Hosting::new(db.clone()))
    .with_notifications(Settings::new(db.clone()))
    .with_act_as(forge_integ::ActAs::new(
        db.clone(),
        Some(ActAsKeys::parse(KEYS).expect("keys")),
    ))
    // The agent-model routes load the model's owner through the marketplace;
    // every caller here is refused before git is touched.
    .with_marketplace(marketplace(db));
    forge_web::app(state, AppConfig::default()).expect("router")
}

fn marketplace(db: &Db) -> forge_marketplace::Marketplace {
    let dir = std::env::temp_dir();
    let git = Git::new(GitConfig::new("git", &dir));
    let storage = StorageRoot::open(&dir).expect("root");
    let browser = SmartHttp::new(git, storage, GitHttpLimits::default()).browse;
    forge_marketplace::Marketplace::new(
        db.clone(),
        browser,
        AgentConfig {
            signing_keys_file: None,
            parts_repository: "marketplace/parts".to_owned(),
            mcp_allowed_hosts: Vec::new(),
            hook_test_image: None,
        },
    )
}

/// The act-as keys of the synthetic kanflow integration.
const KEYS: &str = "1:BwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyAhIiMkJSY= active";

fn ctx(request: &str) -> ChangeContext {
    ChangeContext::new(Actor::System, RequestId::parse(request).expect("id"))
}

/// The callers without a person of their own: a runner, the job it
/// claimed, and a service account acting for olga.
struct Callers {
    runner: String,
    job: String,
    kanflow: String,
    act_as: String,
}

async fn credentials(t: &FreshDb) -> Callers {
    let olga: UserId = users::create(
        &t.db,
        &ctx("req-user-olga"),
        &NewUser::human("olga", "olga", "olga@example.test"),
    )
    .await
    .expect("olga")
    .user_id;
    let g = groups::create(
        &t.db,
        &ctx("req-acme"),
        &NewGroup {
            visibility: forge_core::Visibility::Internal,
            segment: "acme".into(),
            parent: None,
            display_name: "acme".into(),
            description: String::new(),
            owner: olga,
        },
    )
    .await
    .expect("group");
    let web = projects::create(
        &t.db,
        &ctx("req-acme-web"),
        &NewProject::new("web", g.namespace_id, "Web", olga),
    )
    .await
    .expect("project")
    .project_id;
    let runner = register(
        &t.db,
        &ChangeContext::new(
            Actor::User(olga),
            RequestId::parse("req-runner").expect("id"),
        ),
        &NewRunner {
            name: "linux-1".to_owned(),
            description: String::new(),
            tags: Vec::new(),
        },
    )
    .await
    .expect("runner");
    let _pipeline = pipelines::create(
        &t.db,
        &NewPipeline {
            ai_eval_job: None,
            request: PipelineRequest {
                project: web,
                git_ref: RefName::parse("refs/heads/main").expect("ref"),
                sha: ObjectId::parse(&"b".repeat(40)).expect("sha"),
                source: Source::Manual,
                merge_request: None,
                triggered_by: None,
            },
            request_id: "req-seed".to_owned(),
            definition_hash: Some(pipelines::definition_hash(b"version: 1")),
            protected: false,
            copy_mark: pipelines::CopyMark::Open,
            planned: Planned::Jobs(vec![NewCiJob {
                name: "build".to_owned(),
                stage: "build".to_owned(),
                wave: 0,
                needs: Vec::new(),
                image: format!("registry.internal/rust@sha256:{}", "a".repeat(64)),
                timeout_s: 600,
                tags: Vec::new(),
                secrets: Vec::new(),
                manual: false,
                artifacts_keep: false,
            }]),
        },
    )
    .await
    .expect("pipeline");
    let job = lease::claim(&t.db, runner.runner.id)
        .await
        .expect("claim")
        .expect("a job")
        .token
        .reveal();
    // A service account's act-as token, acting for olga.
    let sa = forge_db::service_accounts::create(
        &t.db,
        &ctx("req-sa"),
        &forge_db::service_accounts::NewServiceAccount {
            username: "kanflow-sync".to_owned(),
            display_name: "kanflow".to_owned(),
            owner: olga,
            purpose: "synthetic act-as caller".to_owned(),
        },
        olga,
    )
    .await
    .expect("sa")
    .user_id;
    let _integration = forge_db::integrations::create(
        &t.db,
        &ctx("req-int"),
        &forge_db::integrations::NewIntegration {
            kind: forge_core::IntegrationKind::Kanflow,
            service_account: sa,
            event_types: None,
        },
        olga,
    )
    .await
    .expect("integration");
    let kanflow = forge_db::tokens::issue_for_service_account(
        &t.db,
        &ctx("req-token"),
        &forge_db::tokens::NewToken {
            user: sa,
            name: "kanflow".to_owned(),
            scopes: vec![Scope::ReadApi, Scope::ActAs],
            expires_in: None,
            is_agent: false,
        },
        olga,
    )
    .await
    .expect("token")
    .token
    .reveal();
    Callers {
        runner: format!("Bearer {}", runner.token.reveal()),
        job: format!("Bearer {job}"),
        kanflow: format!("Bearer {kanflow}"),
        act_as: format!("user:{}", olga.get()),
    }
}

/// Every `/api/v1/user*` route of the registry: (method, path template,
/// URI, JSON body). A registered route missing here fails
/// `the_table_covers_every_user_route_of_the_registry`.
const ROUTES: &[(&str, &str, &str, Option<&str>)] = &[
    ("GET", "/api/v1/user", "/api/v1/user", None),
    (
        "GET",
        "/api/v1/user/org-profile",
        "/api/v1/user/org-profile",
        None,
    ),
    ("GET", "/api/v1/user/tokens", "/api/v1/user/tokens", None),
    (
        "POST",
        "/api/v1/user/tokens",
        "/api/v1/user/tokens",
        Some(r#"{"name":"ci","scopes":["read_api"]}"#),
    ),
    (
        "DELETE",
        "/api/v1/user/tokens/{id}",
        "/api/v1/user/tokens/1",
        None,
    ),
    // Plan 24 P2: connected PCs.
    (
        "GET",
        "/api/v1/user/device-connections/pending",
        "/api/v1/user/device-connections/pending?user_code=BCDF-GHJK",
        None,
    ),
    (
        "POST",
        "/api/v1/user/device-connections/decide",
        "/api/v1/user/device-connections/decide",
        Some(r#"{"user_code":"BCDF-GHJK","decision":"approve"}"#),
    ),
    (
        "POST",
        "/api/v1/user/device-connections/loopback",
        "/api/v1/user/device-connections/loopback",
        Some(
            r#"{"client_name":"pc","code_challenge":"E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM","redirect_port":53700,"state":"s"}"#,
        ),
    ),
    ("GET", "/api/v1/user/devices", "/api/v1/user/devices", None),
    (
        "DELETE",
        "/api/v1/user/devices/{id}",
        "/api/v1/user/devices/1",
        None,
    ),
    (
        "POST",
        "/api/v1/user/device-token/rotate",
        "/api/v1/user/device-token/rotate",
        None,
    ),
    // M4 C13: the SSH keys.
    (
        "GET",
        "/api/v1/user/ssh-keys",
        "/api/v1/user/ssh-keys",
        None,
    ),
    (
        "POST",
        "/api/v1/user/ssh-keys",
        "/api/v1/user/ssh-keys",
        Some(
            r#"{"key":"ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAGuL+srU7BTyMdIqbgh4NRqXH1vOCQWfZxL4x1ZB/uN"}"#,
        ),
    ),
    (
        "DELETE",
        "/api/v1/user/ssh-keys/{id}",
        "/api/v1/user/ssh-keys/1",
        None,
    ),
    (
        "GET",
        "/api/v1/user/sessions",
        "/api/v1/user/sessions",
        None,
    ),
    (
        "DELETE",
        "/api/v1/user/sessions/{public_id}",
        "/api/v1/user/sessions/0123456789abcdef",
        None,
    ),
    // ADR-0038 §3.5 (step C): the delegation of approvals.
    (
        "GET",
        "/api/v1/user/approval-delegation",
        "/api/v1/user/approval-delegation",
        None,
    ),
    (
        "PUT",
        "/api/v1/user/approval-delegation",
        "/api/v1/user/approval-delegation",
        Some(
            r#"{"delegate":"bob","starts_at":"2026-12-01T00:00:00Z","ends_at":"2026-12-05T00:00:00Z"}"#,
        ),
    ),
    (
        "DELETE",
        "/api/v1/user/approval-delegation",
        "/api/v1/user/approval-delegation",
        None,
    ),
    (
        "GET",
        "/api/v1/user/notification-preferences",
        "/api/v1/user/notification-preferences",
        None,
    ),
    (
        "PUT",
        "/api/v1/user/notification-preferences",
        "/api/v1/user/notification-preferences",
        Some(r#"{"email_enabled":true,"language":null,"muted_kinds":[]}"#),
    ),
    (
        "GET",
        "/api/v1/user/notifications",
        "/api/v1/user/notifications",
        None,
    ),
    (
        "GET",
        "/api/v1/user/notifications/unread-count",
        "/api/v1/user/notifications/unread-count",
        None,
    ),
    (
        "POST",
        "/api/v1/user/notifications/{id}/read",
        "/api/v1/user/notifications/1/read",
        None,
    ),
    (
        "POST",
        "/api/v1/user/notifications/read-all",
        "/api/v1/user/notifications/read-all",
        Some("{}"),
    ),
    (
        "GET",
        "/api/v1/user/merge-requests",
        "/api/v1/user/merge-requests?scope=authored",
        None,
    ),
    (
        "GET",
        "/api/v1/user/merge-requests/counts",
        "/api/v1/user/merge-requests/counts",
        None,
    ),
    (
        "GET",
        "/api/v1/user/activity",
        "/api/v1/user/activity",
        None,
    ),
    // Plan 20 N1: a person's notes.
    ("GET", "/api/v1/user/notes", "/api/v1/user/notes", None),
    (
        "POST",
        "/api/v1/user/notes",
        "/api/v1/user/notes",
        Some("{}"),
    ), // Plan 16 §11.3 P2: a person's agent models.
    (
        "GET",
        "/api/v1/user/agent-models",
        "/api/v1/user/agent-models",
        None,
    ),
    (
        "POST",
        "/api/v1/user/agent-models",
        "/api/v1/user/agent-models",
        Some(r#"{"name":"m","source":{"base":"synthetic-base@1.0.0"}}"#),
    ),
    (
        "GET",
        "/api/v1/user/agent-models/{id}",
        "/api/v1/user/agent-models/1",
        None,
    ),
    (
        "POST",
        "/api/v1/user/agent-models/{id}/archive",
        "/api/v1/user/agent-models/1/archive",
        None,
    ),
    (
        "GET",
        "/api/v1/user/agent-models/{id}/versions",
        "/api/v1/user/agent-models/1/versions",
        None,
    ),
    (
        "POST",
        "/api/v1/user/agent-models/{id}/versions",
        "/api/v1/user/agent-models/1/versions",
        Some(r#"{"expected_version":1,"source":{"base":"synthetic-base@1.0.0"}}"#),
    ),
    (
        "GET",
        "/api/v1/user/agent-models/{id}/versions/{version}",
        "/api/v1/user/agent-models/1/versions/1",
        None,
    ),
    (
        "GET",
        "/api/v1/user/agent-models/{id}/versions/{version}/export.zip",
        "/api/v1/user/agent-models/1/versions/1/export.zip",
        None,
    ),
    (
        "POST",
        "/api/v1/user/agent-models/{id}/versions/{version}/apply",
        "/api/v1/user/agent-models/1/versions/1/apply",
        Some(r#"{"project_id":1}"#),
    ),
];

/// Token creations whose body the route would refuse (`FG-WEB-0006`): the
/// caller is decided first, so a runner or a job still gets `403`.
const BAD_TOKEN_BODIES: &[&str] = &[
    r#"{"name":"ci","scopes":["no_such_scope"]}"#,
    r#"{"name":"ci","scopes":[]}"#,
];

async fn send(
    db: &Db,
    method: &str,
    uri: &str,
    body: Option<&str>,
    headers: &[(&str, &str)],
) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(uri);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    if body.is_some() {
        req = req.header("content-type", "application/json");
    }
    let req = req
        .body(Body::from(body.unwrap_or_default().to_owned()))
        .expect("request");
    let res = router(db).oneshot(req).await.expect("infallible");
    let status = res.status();
    let raw = res.into_body().collect().await.expect("body").to_bytes();
    (status, serde_json::from_slice(&raw).unwrap_or(Value::Null))
}

#[test]
fn the_table_covers_every_user_route_of_the_registry() {
    let mut registered: Vec<String> = forge_web::app::registry()
        .defs()
        .iter()
        .filter(|d| d.path == "/api/v1/user" || d.path.starts_with("/api/v1/user/"))
        // `HEAD` runs its `GET`'s loader.
        .filter(|d| d.verb != forge_web::registry::Verb::Head)
        .map(|d| format!("{} {}", d.verb.as_str(), d.path))
        .collect();
    registered.sort();
    registered.dedup();
    let mut tested: Vec<String> = ROUTES
        .iter()
        .map(|(method, template, _, _)| format!("{method} {template}"))
        .collect();
    tested.sort();
    tested.dedup();
    let missing: Vec<&String> = registered.iter().filter(|r| !tested.contains(r)).collect();
    let stale: Vec<&String> = tested.iter().filter(|t| !registered.contains(t)).collect();
    assert!(
        missing.is_empty() && stale.is_empty(),
        "ROUTES in crates/forge-web/tests/user_routes_ci_credentials.rs is out of date: \
         registered but untested {missing:?}; tested but not registered {stale:?}"
    );
}

#[tokio::test]
async fn runner_job_and_act_as_credentials_are_refused_on_every_user_route_never_500() {
    let t = FreshDb::migrated().await;
    let c = credentials(&t).await;
    let runner = [("authorization", c.runner.as_str())];
    let job = [("authorization", c.job.as_str())];
    let act_as = [
        ("authorization", c.kanflow.as_str()),
        ("forge-act-as", c.act_as.as_str()),
    ];
    let callers: [(&str, &[(&str, &str)]); 3] =
        [("runner", &runner), ("job", &job), ("act-as", &act_as)];
    let mut requests: Vec<(&str, &str, Option<&str>)> = ROUTES
        .iter()
        .map(|(method, _, uri, body)| (*method, *uri, *body))
        .collect();
    for body in BAD_TOKEN_BODIES {
        requests.push(("POST", "/api/v1/user/tokens", Some(body)));
    }
    let mut wrong = Vec::new();
    for (method, uri, body) in requests {
        for (who, headers) in &callers {
            let (status, json) = send(&t.db, method, uri, body, headers).await;
            let code = json["error_code"].as_str().unwrap_or("");
            if status != StatusCode::FORBIDDEN || code != "FG-AUTH-0003" {
                wrong.push(format!("{who} {method} {uri} {body:?}: {status} {json}"));
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "expected 403 FG-AUTH-0003 (ci_not_allowed / act_as_not_allowed) for:\n{}",
        wrong.join("\n")
    );
}
