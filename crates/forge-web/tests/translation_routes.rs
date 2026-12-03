//! Plan 23 (ADR-0043): a merge request's content translations — `GET
//! …/translations?lang=` read like the merge request (`MergeRequestRead`:
//! a member and a read-only token read it; a Guest of a private project is
//! refused, an outsider is answered 404, anonymous 401), a confidential
//! source's translation withheld from agents, and `POST
//! …/translations/requests` a person's (`TranslationRequest`: an agent
//! token 403, a read-only token 403, an outsider 404), idempotent; a
//! translation that names people notifies nobody. Synthetic data.

#![allow(clippy::expect_used, clippy::panic)] // tests may fail loudly

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use forge_auth::{AccountKind, Credential, Principal, Role, Scope};
use forge_core::llm::translate::{sha256_hex, Lang};
use forge_core::{ProjectId, RequestId, UserId};
use forge_db::change::{Actor, ChangeContext};
use forge_db::projects::{self, NewProject};
use forge_db::test_support::FreshDb;
use forge_db::users::{self, NewUser};
use forge_review::translations::TranslateSettings;
use forge_web::{AppConfig, AppState, Lookups};
use http_body_util::BodyExt;
use serde_json::Value;
use tower::ServiceExt;

/// The route never looks a branch up.
struct NoBranches;

impl forge_review::BranchProbe for NoBranches {
    fn branch_head<'a>(
        &'a self,
        _: forge_core::RepoId,
        _: &'a forge_core::RefName,
        _: &'a str,
    ) -> forge_core::namespace_resolver::LookupFuture<'a, forge_core::ObjectId> {
        Box::pin(async { panic!("no branch is looked up") })
    }
}

fn ctx(request: &str) -> ChangeContext {
    ChangeContext::new(Actor::System, RequestId::parse(request).expect("id"))
}

fn session(user: UserId) -> Principal {
    Principal::authenticated(user, false, true, Credential::Session, AccountKind::Human)
}

fn token(user: UserId, scope: Scope) -> Principal {
    Principal::authenticated(
        user,
        false,
        true,
        Credential::Token(vec![scope]),
        AccountKind::Human,
    )
}

const TITLE: &str = "ログイン画面の不具合を直します";

struct World {
    t: FreshDb,
    developer: UserId,
    outsider: UserId,
    guest: UserId,
    web: ProjectId,
}

impl World {
    async fn new() -> Self {
        let t = FreshDb::migrated().await;
        let user = |name: &'static str| {
            let db = t.db.clone();
            async move {
                users::create(
                    &db,
                    &ctx(&format!("req-user-{name}")),
                    &NewUser::human(name, name, &format!("{name}@example.test")),
                )
                .await
                .expect("user")
            }
        };
        let owner = user("ada").await;
        let developer = user("cy").await;
        let outsider = user("eve").await;
        let guest = user("gil").await;
        let web = projects::create(
            &t.db,
            &ctx("req-web"),
            &NewProject::new("web", owner.namespace_id, "Web", owner.user_id),
        )
        .await
        .expect("web");
        for (who, role) in [
            (developer.user_id, Role::Developer),
            (guest.user_id, Role::Guest),
        ] {
            projects::add_member(&t.db, &ctx("req-member"), web.project_id, who, role)
                .await
                .expect("member");
        }
        let p = web.project_id.get();
        t.commit_audited(
            ("project", p),
            &[
                format!(
                    "INSERT INTO forge.merge_request_counters (project_id, last_iid) VALUES ({p}, 1)"
                ),
                format!(
                    "INSERT INTO forge.merge_requests (project_id, iid, title, author_id, \
                     source_branch, target_branch, head_sha) VALUES ({p}, 1, '{TITLE}', {}, \
                     'refs/heads/feature', 'refs/heads/main', '{}')",
                    owner.user_id.get(),
                    "a".repeat(40)
                ),
            ],
        )
        .await;
        Self {
            t,
            developer: developer.user_id,
            outsider: outsider.user_id,
            guest: guest.user_id,
            web: web.project_id,
        }
    }

    /// A cached translation of the title.
    /// A cached translation of the title (shared by any text with it).
    async fn cached(&self, body: &str, class: &str) {
        self.t
            .exec_superuser(&format!(
                "INSERT INTO forge.content_translations (chunk_sha256, source_lang, target_lang, \
                   prompt_version, model, model_digest, body, input_class) VALUES ('{}', 'ja', \
                   'en', 1, 'other:1b', '{}', '{body}', '{class}')",
                sha256_hex(TITLE),
                "0".repeat(64)
            ))
            .await;
    }

    /// This merge request's own job for the title, done by the worker
    /// from a source of `class`.
    async fn done(&self, class: &str) {
        self.t
            .exec_superuser(&format!(
                "INSERT INTO forge.translation_jobs (subject_kind, subject_id, project_id, \
                   field, source_sha256, target_lang, origin, state, input_class, model, \
                   chunk_sha256s) SELECT 'merge_request', id, project_id, 'title', '{h}', 'en', \
                   'backfill', 'done', '{class}', 'qwen3.8:27b', ARRAY['{h}'] \
                 FROM forge.merge_requests",
                h = sha256_hex(TITLE)
            ))
            .await;
    }

    async fn translated(&self, body: &str, class: &str) {
        self.cached(body, "internal").await;
        self.done(class).await;
    }

    async fn get(
        &self,
        who: Option<Principal>,
        query: &str,
        header: Option<(&str, &str)>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder().method("GET").uri(format!(
            "/api/v1/projects/{}/merge-requests/1/translations{query}",
            self.web.get()
        ));
        if let Some((k, v)) = header {
            builder = builder.header(k, v);
        }
        let mut req = builder.body(Body::empty()).expect("request");
        if let Some(who) = who {
            req.extensions_mut().insert(who);
        }
        self.call(req).await
    }

    async fn post(&self, who: Option<Principal>, body: &str) -> (StatusCode, Value) {
        let mut req = Request::builder()
            .method("POST")
            .uri(format!(
                "/api/v1/projects/{}/merge-requests/1/translations/requests",
                self.web.get()
            ))
            .header("content-type", "application/json")
            .body(Body::from(body.to_owned()))
            .expect("request");
        if let Some(who) = who {
            req.extensions_mut().insert(who);
        }
        self.call(req).await
    }

    async fn call(&self, req: Request<Body>) -> (StatusCode, Value) {
        let state = AppState::new(
            "test",
            Vec::new(),
            Arc::new(self.t.db.clone()),
            Lookups {
                namespaces: Arc::new(self.t.db.clone()),
                projects: Arc::new(self.t.db.clone()),
            },
        )
        .with_review(
            forge_review::Review::new(self.t.db.clone(), Arc::new(NoBranches)).with_translation(
                TranslateSettings {
                    enabled: true,
                    chunk_chars: 1200,
                    languages: Lang::ALL.to_vec(),
                },
            ),
        );
        let res = forge_web::app(state, AppConfig::default())
            .expect("router")
            .oneshot(req)
            .await
            .expect("infallible");
        let status = res.status();
        let raw = res
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes()
            .to_vec();
        (status, serde_json::from_slice(&raw).unwrap_or(Value::Null))
    }
}

fn field<'a>(body: &'a Value, name: &str) -> &'a Value {
    body["fields"]
        .as_array()
        .expect("fields")
        .iter()
        .find(|f| f["field"] == name)
        .expect("field")
}

#[tokio::test]
async fn a_reader_gets_pending_then_ready_with_the_label() {
    let w = World::new().await;
    let (status, body) = w.get(Some(session(w.developer)), "?lang=en", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["enabled"], true);
    assert!(body["label"]
        .as_str()
        .expect("label")
        .contains("機械翻訳 (AI)"));
    assert_eq!(field(&body, "title")["state"], "pending");
    assert_eq!(field(&body, "title")["source_lang"], "ja");
    assert_eq!(field(&body, "description")["state"], "skipped");
    let (_, ja) = w.get(Some(session(w.developer)), "?lang=ja", None).await;
    assert_eq!(field(&ja, "title")["state"], "same_language");
    w.translated("Fix the login screen bug", "internal").await;
    let (_, body) = w
        .get(Some(token(w.developer, Scope::ReadApi)), "?lang=en", None)
        .await;
    let title = field(&body, "title");
    assert_eq!(title["state"], "ready");
    assert_eq!(title["body"], "Fix the login screen bug");
    assert_eq!(title["model"], "qwen3.8:27b");
    // A bad or missing language is the caller's mistake.
    let (status, _) = w.get(Some(session(w.developer)), "?lang=fr", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = w.get(Some(session(w.developer)), "", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    w.t.drop_now().await;
}

#[tokio::test]
async fn another_subjects_cached_translation_is_not_shown_as_this_ones() {
    let w = World::new().await;
    // The shared cache holds the title's chunk (another project translated
    // the same words); this merge request has no job of its own.
    w.cached("Fix the login screen bug", "internal").await;
    let (status, body) = w.get(Some(session(w.developer)), "?lang=en", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let title = field(&body, "title");
    assert_eq!(title["state"], "pending");
    assert_eq!(title["body"], Value::Null);
    assert_eq!(title["model"], Value::Null, "no other subject's model");
    assert_eq!(title["translated_at"], Value::Null, "nor its time");
    w.done("internal").await;
    let (_, body) = w.get(Some(session(w.developer)), "?lang=en", None).await;
    assert_eq!(
        field(&body, "title")["model"],
        "qwen3.8:27b",
        "the job's own model"
    );
    w.t.drop_now().await;
}

#[tokio::test]
async fn reading_is_decided_like_the_merge_request() {
    let w = World::new().await;
    let (status, _) = w.get(Some(session(w.guest)), "?lang=en", None).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a Guest of a private project"
    );
    let (status, _) = w.get(Some(session(w.outsider)), "?lang=en", None).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "an outsider sees no merge request"
    );
    let (status, _) = w.get(None, "?lang=en", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    w.t.drop_now().await;
}

#[tokio::test]
async fn a_confidential_translation_is_withheld_from_agents() {
    let w = World::new().await;
    w.translated("Fix the login screen bug", "confidential")
        .await;
    for (who, header) in [
        (token(w.developer, Scope::ReadApi).as_agent(true), None),
        (
            session(w.developer),
            Some(("forge-context-audience", "agent")),
        ),
    ] {
        let (status, body) = w.get(Some(who), "?lang=en", header).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let title = field(&body, "title");
        assert_eq!(title["state"], "withheld");
        assert_eq!(title["body"], Value::Null);
        assert!(!body.to_string().contains("login screen"), "{body}");
    }
    let (_, body) = w.get(Some(session(w.developer)), "?lang=en", None).await;
    assert_eq!(field(&body, "title")["state"], "ready", "a person reads it");
    w.t.drop_now().await;
}

#[tokio::test]
async fn asking_is_a_persons_and_idempotent() {
    let w = World::new().await;
    let (status, body) = w
        .post(Some(session(w.developer)), r#"{"lang": "en"}"#)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["queued"].as_i64().expect("queued") >= 1);
    let (status, again) = w
        .post(Some(session(w.developer)), r#"{"lang": "en"}"#)
        .await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["queued"], 0, "nothing new for the same text");
    let jobs =
        w.t.json_rows("SELECT field, origin, state FROM forge.translation_jobs ORDER BY field")
            .await;
    assert!(jobs
        .iter()
        .any(|j| j["field"] == "title" && j["origin"] == "on_demand"));
    for (who, code) in [
        (
            token(w.developer, Scope::Api).as_agent(true),
            StatusCode::FORBIDDEN,
        ),
        (token(w.developer, Scope::ReadApi), StatusCode::FORBIDDEN),
        (session(w.outsider), StatusCode::NOT_FOUND),
    ] {
        let (status, body) = w.post(Some(who), r#"{"lang": "en"}"#).await;
        assert_eq!(status, code, "{body}");
    }
    let (status, _) = w.post(None, r#"{"lang": "en"}"#).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = w
        .post(Some(session(w.developer)), r#"{"lang": "fr"}"#)
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    w.t.drop_now().await;
}

#[tokio::test]
async fn a_translation_naming_people_notifies_nobody() {
    let w = World::new().await;
    w.translated("Fix the login screen, thanks @cy and closes #1", "internal")
        .await;
    let before = w
        .t
        .json_rows("SELECT (SELECT count(*) FROM forge.notifications) + (SELECT count(*) FROM forge.in_app_notifications) AS n")
        .await;
    let (status, body) = w.get(Some(session(w.developer)), "?lang=en", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(field(&body, "title")["body"]
        .as_str()
        .expect("body")
        .contains("@cy"));
    let after = w
        .t
        .json_rows("SELECT (SELECT count(*) FROM forge.notifications) + (SELECT count(*) FROM forge.in_app_notifications) AS n")
        .await;
    assert_eq!(before, after, "reading a translation notifies nobody");
    let state =
        w.t.json_rows("SELECT state FROM forge.merge_requests")
            .await;
    assert_eq!(
        state[0]["state"], "open",
        "a closing keyword in a translation closes nothing"
    );
    w.t.drop_now().await;
}
