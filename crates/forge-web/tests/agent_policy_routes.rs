#![allow(clippy::expect_used, clippy::panic)] // tests may fail loudly (rust/testing.md)
//! Plan 16 §11.5 P4 through the product router, against the development
//! database: the instance's community-part policy is read by every
//! signed-in account and set only in an administrator's own web session
//! (a token, an agent, a non-administrator: 403), audited once per change;
//! a merge request's `…/agent-lock` names the community parts its source
//! branch's lock pins (the "未審査の部品を含む" band) and whether the
//! instance forbids them. Synthetic data only.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use forge_auth::{AccountKind, Credential, Principal, Role};
use forge_core::config::AgentConfig;
use forge_core::{RequestId, Scope, UserId};
use forge_db::change::{Actor, ChangeContext};
use forge_db::projects::{self, NewProject};
use forge_db::repositories;
use forge_db::test_support::FreshDb;
use forge_db::users::{self, NewUser};
use forge_errors::{ErrorCode, ForgeError};
use forge_git::{Git, GitConfig, StorageRoot};
use forge_web::{AppConfig, AppState, GitHttpLimits, Lookups, SmartHttp};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

const POLICY: &str = "/api/v1/agent-community-policy";
const ADMIN_POLICY: &str = "/api/v1/admin/agent-community-policy";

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

fn token(user: UserId, admin: bool, scopes: &[Scope]) -> Principal {
    Principal::authenticated(
        user,
        admin,
        true,
        Credential::Token(scopes.to_vec()),
        AccountKind::Human,
    )
}

async fn send(
    router: &axum::Router,
    method: &str,
    uri: &str,
    who: Principal,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(uri);
    if body.is_some() {
        req = req.header("content-type", "application/json");
    }
    let mut req = req
        .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
        .expect("request");
    req.extensions_mut().insert(who);
    let res = router.clone().oneshot(req).await.expect("infallible");
    let status = res.status();
    let bytes = res
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes()
        .to_vec();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn code(v: &Value) -> &str {
    v["error_code"].as_str().unwrap_or("")
}

fn plumb(repo: &std::path::Path, args: &[&str], input: Option<&[u8]>) -> String {
    use std::io::Write as _;
    let mut child = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(repo)
        .args(args)
        .env("GIT_AUTHOR_NAME", "forge-test")
        .env("GIT_AUTHOR_EMAIL", "forge-test@example.invalid")
        .env("GIT_COMMITTER_NAME", "forge-test")
        .env("GIT_COMMITTER_EMAIL", "forge-test@example.invalid")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("git");
    let mut stdin = child.stdin.take().expect("stdin");
    if let Some(input) = input {
        stdin.write_all(input).expect("write");
    }
    drop(stdin);
    let out = child.wait_with_output().expect("wait");
    assert!(out.status.success(), "git {args:?}");
    String::from_utf8(out.stdout)
        .expect("utf8")
        .trim()
        .to_owned()
}

/// A commit of `files` (paths with at most one directory).
fn commit_on(repo: &std::path::Path, files: &[(&str, &str)]) -> String {
    use std::collections::BTreeMap;
    let mut dirs: BTreeMap<&str, String> = BTreeMap::new();
    let mut top = String::new();
    for (path, content) in files {
        let blob = plumb(
            repo,
            &["hash-object", "-w", "--stdin"],
            Some(content.as_bytes()),
        );
        match path.split_once('/') {
            Some((dir, name)) => dirs
                .entry(dir)
                .or_default()
                .push_str(&format!("100644 blob {blob}\t{name}\n")),
            None => top.push_str(&format!("100644 blob {blob}\t{path}\n")),
        }
    }
    for (dir, listing) in dirs {
        let tree = plumb(repo, &["mktree"], Some(listing.as_bytes()));
        top.push_str(&format!("040000 tree {tree}\t{dir}\n"));
    }
    let tree = plumb(repo, &["mktree"], Some(top.as_bytes()));
    plumb(
        repo,
        &["commit-tree", tree.as_str(), "-m", "synthetic"],
        None,
    )
}

const LOCK: &str = r#"{"schema_version":1,"parts":[
    {"slug":"claude-code-v2","kind":"adapter","version":"1.0.0","digest":"sha256:00","signature":"s","key_id":"1","files":[]},
    {"slug":"@ada/notes","kind":"skill","version":"1.2.0","digest":"sha256:00","signature":"s","key_id":"1","tier":"community","files":[]}
]}"#;

struct World {
    t: FreshDb,
    _home: tempfile::TempDir,
    _root: tempfile::TempDir,
    router: axum::Router,
    admin: UserId,
    ada: UserId,
    outsider: UserId,
    project: i64,
}

async fn world() -> World {
    let t = FreshDb::migrated().await;
    let mut ids = Vec::new();
    for name in ["root", "ada", "eve"] {
        let u = users::create(
            &t.db,
            &ctx(&format!("req-user-{name}")),
            &NewUser::human(name, name, &format!("{name}@example.test")),
        )
        .await
        .expect("user");
        ids.push(u);
    }
    let web = projects::create(
        &t.db,
        &ctx("req-web"),
        &NewProject::new("web", ids[1].namespace_id, "Web", ids[1].user_id),
    )
    .await
    .expect("web");
    projects::add_member(
        &t.db,
        &ctx("req-member"),
        web.project_id,
        ids[0].user_id,
        Role::Reporter,
    )
    .await
    .expect("member");
    let _ready = repositories::mark_ready(&t.db, &ctx("req-ready"), web.repository_id)
        .await
        .expect("ready");
    let home = tempfile::tempdir().expect("home");
    let root = tempfile::tempdir().expect("root");
    let git = Git::new(GitConfig::new("git", home.path()));
    let storage = StorageRoot::open(root.path()).expect("root");
    let path = storage
        .init_bare(&git, web.repository_id, uuid::Uuid::new_v4(), None)
        .await
        .expect("init");
    let base = commit_on(&path, &[("README.md", "base\n")]);
    plumb(&path, &["update-ref", "refs/heads/main", &base], None);
    let with_lock = commit_on(
        &path,
        &[
            ("README.md", "base\n"),
            (".gitstation/agent.lock.json", LOCK),
        ],
    );
    plumb(
        &path,
        &["update-ref", "refs/heads/unreviewed", &with_lock],
        None,
    );
    plumb(&path, &["update-ref", "refs/heads/plain", &base], None);
    let p = web.project_id.get();
    let author = ids[1].user_id.get();
    let mr = |iid: i64, branch: &str, head: &str| {
        format!(
            "INSERT INTO forge.merge_requests (project_id, iid, title, author_id, \
             source_branch, target_branch, head_sha) VALUES ({p}, {iid}, 'synthetic', {author}, \
             'refs/heads/{branch}', 'refs/heads/main', '{head}')"
        )
    };
    t.commit_audited(
        ("project", p),
        &[
            format!(
                "INSERT INTO forge.merge_request_counters (project_id, last_iid) VALUES ({p}, 3)"
            ),
            mr(1, "unreviewed", &with_lock),
            mr(2, "plain", &base),
            mr(3, "gone", &base),
        ],
    )
    .await;
    let smart = SmartHttp::new(git, storage, GitHttpLimits::default())
        .with_push(Arc::new(t.db.clone()), Arc::new(t.db.clone()));
    // The merge request routes load through forge-review.
    let review = forge_review::Review::new(t.db.clone(), Arc::new(smart.browse.clone()));
    let market = forge_marketplace::Marketplace::new(
        t.db.clone(),
        smart.browse.clone(),
        AgentConfig {
            signing_keys_file: None,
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
    .with_review(review)
    .with_marketplace(market);
    let router = forge_web::app(state, AppConfig::default()).expect("router");
    World {
        admin: ids[0].user_id,
        ada: ids[1].user_id,
        outsider: ids[2].user_id,
        project: p,
        t,
        _home: home,
        _root: root,
        router,
    }
}

impl World {
    async fn audit_rows(&self) -> usize {
        self.t
            .json_rows(
                "SELECT id FROM forge.audit_log WHERE action = 'agent_community_policy.changed'",
            )
            .await
            .len()
    }
}

/// Only an administrator's own session sets the policy; everybody reads it.
#[tokio::test]
async fn the_policy_is_set_in_an_administrators_session_only() {
    let w = world().await;
    let (s, v) = send(&w.router, "GET", POLICY, session(w.ada, false), None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["forbidden"], false);
    assert!(v["changed"].is_null());
    assert_eq!(v["published_community_versions"], 0);
    let (s, _) = send(
        &w.router,
        "GET",
        POLICY,
        token(w.ada, false, &[Scope::ReadApi]),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    let forbid = || Some(json!({"forbidden": true}));
    // Not an administrator; an administrator's token (admin and api
    // scopes): 403, nothing written.
    for who in [
        session(w.ada, false),
        token(w.admin, true, &[Scope::Admin, Scope::Api]),
    ] {
        let (s, v) = send(&w.router, "PUT", ADMIN_POLICY, who, forbid()).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
        assert!(code(&v).starts_with("FG-AUTH-"), "{v}");
    }
    // Anonymous: 401, nothing written.
    let (s, _) = send(
        &w.router,
        "PUT",
        ADMIN_POLICY,
        Principal::anonymous(),
        forbid(),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert_eq!(w.audit_rows().await, 0);

    let (s, v) = send(
        &w.router,
        "PUT",
        ADMIN_POLICY,
        session(w.admin, true),
        forbid(),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["forbidden"], true);
    assert_eq!(v["updated"], true);
    assert_eq!(v["changed"]["by"], w.admin.get());
    // Who changed it is the administrators' to see.
    let (_, v) = send(&w.router, "GET", POLICY, session(w.ada, false), None).await;
    assert_eq!(v["forbidden"], true);
    assert!(v["changed"]["by"].is_null(), "{v}");
    assert!(v["changed"]["at"].is_string(), "{v}");
    let (_, v) = send(&w.router, "GET", POLICY, session(w.admin, true), None).await;
    assert_eq!(v["changed"]["by"], w.admin.get());
    // The same value again changes nothing.
    let (s, v) = send(
        &w.router,
        "PUT",
        ADMIN_POLICY,
        session(w.admin, true),
        forbid(),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["updated"], false);
    assert_eq!(w.audit_rows().await, 1);
    // A body outside its shape.
    let (s, _) = send(
        &w.router,
        "PUT",
        ADMIN_POLICY,
        session(w.admin, true),
        Some(json!({"forbidden": "yes"})),
    )
    .await;
    assert!(s.is_client_error(), "{s}");
    w.t.drop_now().await;
}

/// The band's data: the community parts of the source branch's lock.
#[tokio::test]
async fn a_merge_request_names_the_unreviewed_parts_of_its_lock() {
    let w = world().await;
    let url = |iid: i64| {
        format!(
            "/api/v1/projects/{}/merge-requests/{iid}/agent-lock",
            w.project
        )
    };
    let (s, v) = send(&w.router, "GET", &url(1), session(w.ada, false), None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["has_lock"], true);
    assert_eq!(v["parts"], 2);
    assert_eq!(v["community_parts"], json!(["@ada/notes@1.2.0"]));
    assert_eq!(v["unreviewed"], true);
    assert_eq!(v["community_forbidden"], false);
    // A Reporter's read token reads it too.
    let (s, _) = send(
        &w.router,
        "GET",
        &url(1),
        token(w.admin, false, &[Scope::ReadApi]),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    // No lock; a branch that is gone.
    let (_, v) = send(&w.router, "GET", &url(2), session(w.ada, false), None).await;
    assert_eq!(v["has_lock"], false);
    assert_eq!(v["unreviewed"], false);
    let (_, v) = send(&w.router, "GET", &url(3), session(w.ada, false), None).await;
    assert!(v["head_sha"].is_null(), "{v}");
    assert_eq!(v["unreviewed"], false);
    // Forbidden now: said on the same answer.
    send(
        &w.router,
        "PUT",
        ADMIN_POLICY,
        session(w.admin, true),
        Some(json!({"forbidden": true})),
    )
    .await;
    let (_, v) = send(&w.router, "GET", &url(1), session(w.ada, false), None).await;
    assert_eq!(v["community_forbidden"], true);
    // A non-member of the private project: 404 on an existing merge
    // request (never 403: the project is not disclosed); anonymous: 401;
    // a merge request that does not exist: 404.
    let (s, v) = send(&w.router, "GET", &url(1), session(w.outsider, false), None).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{v}");
    assert!(v.get("community_parts").is_none(), "{v}");
    let (s, _) = send(&w.router, "GET", &url(1), Principal::anonymous(), None).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let (s, v) = send(&w.router, "GET", &url(9), session(w.ada, false), None).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{v}");
    w.t.drop_now().await;
}
