#![allow(clippy::expect_used, clippy::panic)] // tests may fail loudly (rust/testing.md)
// Tests sign with a synthetic seed (clippy.toml).
#![allow(clippy::disallowed_methods)]
//! The builder without a project and a person's agent models (plan 16
//! §11.3 P2) through the product router, against the development database:
//! the preview and the ZIP write nothing and give the same bytes every
//! time; a model is saved and versioned (compare-and-swap) in its owner's
//! web session only, read by its owner only (404 for anyone else,
//! administrators included), and applied only by its owner to a project
//! they may build in. Synthetic data only.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use forge_auth::{AccountKind, Credential, Principal};
use forge_core::config::AgentConfig;
use forge_core::{ProjectId, RequestId, Scope, UserId, Visibility};
use forge_db::change::{Actor, ChangeContext};
use forge_db::projects::{self, NewProject};
use forge_db::test_support::FreshDb;
use forge_db::users::{self, NewUser};
use forge_errors::{ErrorCode, ForgeError};
use forge_git::{Git, GitConfig, StorageRoot};
use forge_web::{AppConfig, AppState, GitHttpLimits, Lookups, SmartHttp};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

const SEED: [u8; 32] = [7u8; 32];
const PREVIEW: &str = "/api/v1/agent-builder/preview";
const EXPORT: &str = "/api/v1/agent-builder/export.zip";
const MODELS: &str = "/api/v1/user/agent-models";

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

fn ctx(user: Option<UserId>, request: &str) -> ChangeContext {
    let actor = user.map_or(Actor::System, Actor::User);
    ChangeContext::new(actor, RequestId::parse(request).expect("id"))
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

struct Answer {
    status: StatusCode,
    content_type: String,
    bytes: Vec<u8>,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.bytes).unwrap_or(Value::Null)
    }
}

async fn send(
    router: &axum::Router,
    method: &str,
    uri: &str,
    who: Principal,
    body: Option<Value>,
) -> Answer {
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
    let content_type = res
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let bytes = res
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes()
        .to_vec();
    Answer {
        status,
        content_type,
        bytes,
    }
}

fn code(v: &Value) -> &str {
    v["error_code"].as_str().unwrap_or("")
}

struct World {
    t: FreshDb,
    _home: tempfile::TempDir,
    _root: tempfile::TempDir,
    router: axum::Router,
    olga: UserId,
    dave: UserId,
    project: ProjectId,
}

async fn world() -> World {
    let t = FreshDb::migrated().await;
    let mut ids = Vec::new();
    for name in ["olga", "dave"] {
        let u = users::create(
            &t.db,
            &ctx(None, &format!("req-{name}")),
            &NewUser::human(name, name, &format!("{name}@example.test")),
        )
        .await
        .expect("user");
        ids.push(u);
    }
    let mut new = NewProject::new("app", ids[0].namespace_id, "app", ids[0].user_id);
    new.visibility = Visibility::Private;
    let app = projects::create(&t.db, &ctx(None, "req-app"), &new)
        .await
        .expect("project");
    let home = tempfile::tempdir().expect("home");
    let root = tempfile::tempdir().expect("root");
    let git = Git::new(GitConfig::new("git", home.path()));
    let storage = StorageRoot::open(root.path()).expect("root");
    let smart = SmartHttp::new(git, storage, GitHttpLimits::default())
        .with_push(Arc::new(t.db.clone()), Arc::new(t.db.clone()));
    let browser = smart.browse.clone();
    let public = forge_agent::public_key_from_seed(&SEED).expect("public key");
    t.exec_superuser(&format!(
        "SELECT forge.agent_signing_key_manage('register', '1', '{public}', NULL, 'req-key')"
    ))
    .await;
    let market = forge_marketplace::Marketplace::new(
        t.db.clone(),
        browser,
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
    .with_marketplace(market);
    let router = forge_web::app(state, AppConfig::default()).expect("router");
    let w = World {
        olga: ids[0].user_id,
        dave: ids[1].user_id,
        project: app.project_id,
        t,
        _home: home,
        _root: root,
        router,
    };
    w.publish(
        "claude-code-v2",
        "adapter",
        &[("CLAUDE.md", "# Synthetic\n")],
    )
    .await;
    w.publish(
        "rust-reviewer",
        "agent",
        &[(".claude/agents/rust-reviewer.md", "# reviewer\n")],
    )
    .await;
    w
}

impl World {
    /// Publish `slug@1.0.0` (signed, stable).
    async fn publish(&self, slug: &str, kind: &str, files: &[(&str, &str)]) {
        let paths: Vec<String> = files.iter().map(|(p, _)| format!("\"{p}\"")).collect();
        let toml = format!(
            "slug = \"{slug}\"\nkind = \"{kind}\"\nversion = \"1.0.0\"\nfiles = [{}]\n",
            paths.join(", ")
        );
        let mut entries = vec![forge_agent::TreeEntry::file(forge_agent::MANIFEST, toml)];
        for (p, c) in files {
            entries.push(forge_agent::TreeEntry::file(p, *c));
        }
        let part = forge_agent::parse_part(&entries).expect("part");
        let signature = forge_agent::sign_digest(&SEED, &part.digest).expect("sign");
        let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
        forge_db::agent_marketplace::publish_version(
            &self.t.db,
            &ctx(Some(self.olga), &format!("req-pub-{slug}")),
            &forge_db::agent_marketplace::NewPartVersion {
                slug: slug.to_owned(),
                kind: kind.to_owned(),
                source_project: self.project,
                version: "1.0.0".to_owned(),
                source_sha: "a".repeat(40),
                tag: format!("{slug}/v1.0.0"),
                tag_object: "a".repeat(40),
                tag_pusher: Some(self.olga),
                tag_authors: Vec::new(),
                manifest: json!({"slug": slug, "kind": kind, "version": "1.0.0", "requires": []}),
                digest: part.digest.to_string(),
                signature,
                key_id: "1".to_owned(),
                capabilities: Vec::new(),
                published_by: self.olga,
                ci_pipeline_id: Some(1),
                tier: "official",
                owner: None,
                hook_test_pipeline_id: None,
                files: part
                    .files
                    .iter()
                    .map(|f| forge_db::agent_marketplace::NewPartFile {
                        path: f.path.clone(),
                        mode: "100644",
                        sha256: hex(&f.sha256),
                        content: f.content.clone(),
                    })
                    .collect(),
            },
        )
        .await
        .expect("publish");
        forge_db::agent_marketplace::set_channel_stable(
            &self.t.db,
            &ctx(Some(self.olga), &format!("req-stable-{slug}")),
            slug,
            "1.0.0",
        )
        .await
        .expect("stable");
    }

    async fn audit_rows(&self, action: &str) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM forge.audit_log WHERE action = $1")
            .bind(action)
            .fetch_one(self.t.db.pool().executor())
            .await
            .expect("count")
    }
}

fn pinned() -> Value {
    json!({"selection": [
        {"slug": "claude-code-v2", "version": "1.0.0"},
        {"slug": "rust-reviewer", "version": "1.0.0"},
    ]})
}

#[tokio::test]
async fn the_preview_and_the_zip_write_nothing_and_are_the_same_bytes() {
    let w = world().await;
    let body = json!({ "source": pinned() });
    let a = send(
        &w.router,
        "POST",
        PREVIEW,
        session(w.olga, false),
        Some(body.clone()),
    )
    .await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.json());
    let v = a.json();
    assert!(v["lock_digest"]
        .as_str()
        .is_some_and(|d| d.starts_with("sha256:")));
    assert!(!v["lock"].as_str().unwrap_or("").contains("project_id"));
    assert_eq!(v["files"].as_array().map(Vec::len), Some(3));
    // A token with read_api may build too (it writes nothing).
    let t = send(
        &w.router,
        "POST",
        EXPORT,
        token(w.dave, &[Scope::ReadApi]),
        Some(body.clone()),
    )
    .await;
    assert_eq!(t.status, StatusCode::OK);
    assert_eq!(t.content_type, "application/zip");
    let again = send(
        &w.router,
        "POST",
        EXPORT,
        session(w.olga, false),
        Some(body),
    )
    .await;
    assert_eq!(t.bytes, again.bytes, "the same versions, the same bytes");
    let files = forge_agent::read_export_zip(&t.bytes).expect("zip");
    assert!(files.contains_key(forge_agent::LOCK_PATH));
    // A selection that cannot be built.
    let bad = json!({"source": {"selection": [{"slug": "missing", "version": "1.0.0"}]}});
    let e = send(
        &w.router,
        "POST",
        PREVIEW,
        session(w.olga, false),
        Some(bad),
    )
    .await;
    assert_eq!(e.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(code(&e.json()), "FG-AGENT-0008");
    assert_eq!(w.audit_rows("agent_model.created").await, 0);
    w.t.drop_now().await;
}

#[tokio::test]
async fn a_model_is_saved_in_its_owners_session_and_read_by_its_owner_only() {
    let w = world().await;
    let create = json!({"name": "Rust backend", "source": pinned()});
    // Not with a token (a person's browser only).
    let refused = send(
        &w.router,
        "POST",
        MODELS,
        token(w.olga, &[Scope::Api]),
        Some(create.clone()),
    )
    .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    let made = send(
        &w.router,
        "POST",
        MODELS,
        session(w.olga, false),
        Some(create),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.json());
    let v = made.json();
    let id = v["model_id"].as_i64().expect("id");
    assert_eq!(v["version"], 1);
    assert_eq!(w.audit_rows("agent_model.created").await, 1);
    let one = format!("{MODELS}/{id}");
    // The owner reads it, with a token too.
    let r = send(
        &w.router,
        "GET",
        &one,
        token(w.olga, &[Scope::ReadApi]),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.json()["latest_version"], 1);
    // Anyone else: the invisible model's 404, an administrator included.
    for who in [session(w.dave, false), session(w.dave, true)] {
        let r = send(&w.router, "GET", &one, who, None).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND);
        assert_eq!(code(&r.json()), "FG-REPO-0005");
    }
    let zip_path = format!("{one}/versions/1/export.zip");
    let r = send(&w.router, "GET", &zip_path, session(w.dave, true), None).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let listed = send(&w.router, "GET", MODELS, session(w.dave, false), None).await;
    assert_eq!(listed.json()["models"].as_array().map(Vec::len), Some(0));
    // The saved version's ZIP is the preview's ZIP.
    let mine = send(
        &w.router,
        "GET",
        &zip_path,
        token(w.olga, &[Scope::ReadApi]),
        None,
    )
    .await;
    assert_eq!(mine.status, StatusCode::OK);
    let preview = send(
        &w.router,
        "POST",
        EXPORT,
        session(w.olga, false),
        Some(json!({"source": pinned()})),
    )
    .await;
    assert_eq!(mine.bytes, preview.bytes);
    w.t.drop_now().await;
}

#[tokio::test]
async fn a_new_version_is_a_compare_and_swap_and_archive_is_final() {
    let w = world().await;
    let made = send(
        &w.router,
        "POST",
        MODELS,
        session(w.olga, false),
        Some(json!({"name": "m", "source": pinned()})),
    )
    .await;
    let id = made.json()["model_id"].as_i64().expect("id");
    let versions = format!("{MODELS}/{id}/versions");
    let only_adapter = json!({"selection": [{"slug": "claude-code-v2", "version": "1.0.0"}]});
    let save = json!({"expected_version": 1, "source": only_adapter});
    let v2 = send(
        &w.router,
        "POST",
        &versions,
        session(w.olga, false),
        Some(save.clone()),
    )
    .await;
    assert_eq!(v2.status, StatusCode::CREATED, "{}", v2.json());
    assert_eq!(v2.json()["version"], 2);
    // The same view again: another save came first.
    let stale = send(
        &w.router,
        "POST",
        &versions,
        session(w.olga, false),
        Some(save.clone()),
    )
    .await;
    assert_eq!(stale.status, StatusCode::CONFLICT);
    assert_eq!(code(&stale.json()), "FG-AGENT-0023");
    // Another person: 404, never a conflict that tells the model exists.
    let foreign = send(
        &w.router,
        "POST",
        &versions,
        session(w.dave, false),
        Some(save),
    )
    .await;
    assert_eq!(foreign.status, StatusCode::NOT_FOUND);
    let listed = send(&w.router, "GET", &versions, session(w.olga, false), None).await;
    assert_eq!(listed.json()["versions"].as_array().map(Vec::len), Some(2));
    let archive = format!("{MODELS}/{id}/archive");
    let tokened = send(
        &w.router,
        "POST",
        &archive,
        token(w.olga, &[Scope::Api]),
        None,
    )
    .await;
    assert_eq!(tokened.status, StatusCode::FORBIDDEN);
    let a = send(&w.router, "POST", &archive, session(w.olga, false), None).await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.json());
    assert_eq!(a.json()["archived_now"], true);
    let after = json!({"expected_version": 2, "source": pinned()});
    let refused = send(
        &w.router,
        "POST",
        &versions,
        session(w.olga, false),
        Some(after),
    )
    .await;
    assert_eq!(refused.status, StatusCode::CONFLICT);
    assert_eq!(code(&refused.json()), "FG-AGENT-0023");
    w.t.drop_now().await;
}

#[tokio::test]
async fn a_model_is_applied_only_by_its_owner_where_they_may_build() {
    let w = world().await;
    // dave's own model.
    let made = send(
        &w.router,
        "POST",
        MODELS,
        session(w.dave, false),
        Some(json!({"name": "dave's", "source": pinned()})),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.json());
    let id = made.json()["model_id"].as_i64().expect("id");
    let apply = format!("{MODELS}/{id}/versions/1/apply");
    let body = json!({"project_id": w.project.get()});
    // dave cannot build in olga's private project (it does not exist for him).
    let r = send(
        &w.router,
        "POST",
        &apply,
        session(w.dave, false),
        Some(body.clone()),
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    // olga may build there, but dave's model does not exist for her.
    let r = send(
        &w.router,
        "POST",
        &apply,
        session(w.olga, false),
        Some(body),
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert_eq!(code(&r.json()), "FG-REPO-0005");
    w.t.drop_now().await;
}
