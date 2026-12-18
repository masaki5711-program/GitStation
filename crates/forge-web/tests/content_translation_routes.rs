//! Plan 23 phase 2 (ADR-0043 Amendment 2026-12-18): the machine
//! translation of documents and wiki pages — `GET …/documents/{doc_id}/
//! machine-translation?lang=` and `GET …/wiki/translations?path=&lang=`
//! read with the project's browse (`RepoBrowse`: a member reads it, an
//! outsider is answered 404, anonymous 401), a document confidential at the
//! tip answered 404 to an agent, a translation of confidential text
//! withheld from agents, a person's translation winning (`human`), a too
//! large one said so; and `POST` a person's (`TranslationRequest`: an
//! agent token 403, a read-only token 403, an outsider 404), idempotent.
//! Synthetic data.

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

const TEXT: &str = "ログイン画面の不具合を直します";
const SECTIONED: &str = "\n## 範囲\n\nベルトの幅は 12 mm とし、温度は 40 °C までとします。\n";

struct World {
    t: FreshDb,
    developer: UserId,
    outsider: UserId,
    spec: ProjectId,
    wiki: ProjectId,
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
        let project = |path: &'static str| {
            let db = t.db.clone();
            let ns = owner.namespace_id;
            let by = owner.user_id;
            async move {
                projects::create(
                    &db,
                    &ctx(&format!("req-p-{path}")),
                    &NewProject::new(path, ns, path, by),
                )
                .await
                .expect("project")
                .project_id
            }
        };
        let spec = project("spec").await;
        let home = project("home").await;
        let wiki = project("home-wiki").await;
        for p in [spec, wiki] {
            projects::add_member(
                &t.db,
                &ctx("req-member"),
                p,
                developer.user_id,
                Role::Developer,
            )
            .await
            .expect("member");
        }
        t.exec_superuser(&format!(
            "INSERT INTO forge.project_wikis (project_id, wiki_project_id, linked_by) \
             VALUES ({}, {}, {})",
            home.get(),
            wiki.get(),
            owner.user_id.get()
        ))
        .await;
        let w = Self {
            t,
            developer: developer.user_id,
            outsider: outsider.user_id,
            spec,
            wiki,
        };
        w.entry(
            spec,
            "specs/SPEC-0001.md",
            &format!("\n{TEXT}\n"),
            "internal",
        )
        .await;
        w.entry(spec, "SPEC-0002.md", SECTIONED, "internal").await;
        w.entry(
            spec,
            "SECRET-0001.md",
            &format!("\n{TEXT}\n"),
            "confidential",
        )
        .await;
        w.entry(wiki, "WIKI-0001.md", &format!("\n{TEXT}\n"), "internal")
            .await;
        w
    }

    async fn entry(&self, project: ProjectId, path: &str, body: &str, class: &str) {
        self.t
            .exec_superuser(&format!(
                "INSERT INTO forge.search_entries (source_kind, project_id, source_key, title, \
                   body_text, tokens, classification, source_updated_at) \
                 VALUES ('document', {}, '{path}', 't', '{body}', ''::tsvector, '{class}', now())",
                project.get()
            ))
            .await;
    }

    /// The shared cache holds the translation of [`TEXT`], and `kind`'s
    /// own job for `field` is done from a source of `class`.
    async fn translated(&self, kind: &str, project: ProjectId, field: &str, class: &str) {
        let h = sha256_hex(TEXT);
        self.t
            .exec_superuser(&format!(
                "INSERT INTO forge.content_translations (chunk_sha256, source_lang, target_lang, \
                   prompt_version, model, model_digest, body, input_class) VALUES ('{h}', 'ja', \
                   'en', 1, 'qwen4:9b', '{}', 'Fix the login screen bug', 'internal') \
                 ON CONFLICT DO NOTHING; \
                 INSERT INTO forge.translation_jobs (subject_kind, subject_id, project_id, \
                   field, source_sha256, target_lang, origin, state, input_class, model, \
                   chunk_sha256s) VALUES ('{kind}', {p}, {p}, '{field}', '{h}', 'en', \
                   'backfill', 'done', '{class}', 'qwen4:9b', ARRAY['{h}'])",
                "0".repeat(64),
                p = project.get()
            ))
            .await;
    }

    async fn send(
        &self,
        method: &str,
        uri: String,
        who: Option<Principal>,
        body: Option<&str>,
        header: Option<(&str, &str)>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder().method(method).uri(uri);
        if body.is_some() {
            builder = builder.header("content-type", "application/json");
        }
        if let Some((k, v)) = header {
            builder = builder.header(k, v);
        }
        let mut req = builder
            .body(Body::from(body.unwrap_or_default().to_owned()))
            .expect("request");
        if let Some(who) = who {
            req.extensions_mut().insert(who);
        }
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

    async fn doc(&self, id: &str, query: &str, who: Option<Principal>) -> (StatusCode, Value) {
        self.send(
            "GET",
            format!(
                "/api/v1/projects/{}/documents/{id}/machine-translation{query}",
                self.spec.get()
            ),
            who,
            None,
            None,
        )
        .await
    }

    async fn ask_doc(&self, id: &str, who: Option<Principal>, body: &str) -> (StatusCode, Value) {
        self.send(
            "POST",
            format!(
                "/api/v1/projects/{}/documents/{id}/machine-translation",
                self.spec.get()
            ),
            who,
            Some(body),
            None,
        )
        .await
    }
}

#[tokio::test]
async fn a_document_reader_gets_pending_then_ready_by_section() {
    let w = World::new().await;
    let (status, body) = w
        .doc("SPEC-0001", "?lang=en", Some(session(w.developer)))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["label"]
        .as_str()
        .expect("label")
        .contains("機械翻訳 (AI)"));
    assert_eq!(body["path"], "specs/SPEC-0001.md");
    assert_eq!(body["human"], false);
    assert_eq!(body["fields"][0]["field"], "doc:SPEC-0001#0");
    assert_eq!(body["fields"][0]["state"], "pending");
    w.translated("document", w.spec, "doc:SPEC-0001#0", "internal")
        .await;
    let (_, body) = w
        .doc(
            "SPEC-0001",
            "?lang=en",
            Some(token(w.developer, Scope::ReadApi)),
        )
        .await;
    assert_eq!(body["fields"][0]["state"], "ready", "{body}");
    assert_eq!(body["fields"][0]["body"], "Fix the login screen bug");
    assert_eq!(body["fields"][0]["model"], "qwen4:9b");
    // Sections carry their headings.
    let (_, body) = w
        .doc("SPEC-0002", "?lang=en", Some(session(w.developer)))
        .await;
    assert_eq!(body["fields"][0]["heading"], "範囲", "{body}");
    // A bad language, a missing document id.
    let (status, _) = w
        .doc("SPEC-0001", "?lang=fr", Some(session(w.developer)))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, body) = w
        .doc("NONE-0001", "?lang=en", Some(session(w.developer)))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["path"], Value::Null, "not indexed: nothing to show");
    w.t.drop_now().await;
}

#[tokio::test]
async fn reading_is_decided_like_browsing_the_project() {
    let w = World::new().await;
    let (status, _) = w
        .doc("SPEC-0001", "?lang=en", Some(session(w.outsider)))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "an outsider sees no project");
    let (status, _) = w.doc("SPEC-0001", "?lang=en", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    w.t.drop_now().await;
}

#[tokio::test]
async fn confidential_text_never_reaches_an_agent() {
    let w = World::new().await;
    w.translated("document", w.spec, "doc:SECRET-0001#0", "confidential")
        .await;
    w.translated("document", w.spec, "doc:SPEC-0001#0", "confidential")
        .await;
    // A person reads a confidential document's translation (on-prem).
    let (_, body) = w
        .doc("SECRET-0001", "?lang=en", Some(session(w.developer)))
        .await;
    assert_eq!(body["fields"][0]["state"], "ready", "{body}");
    let agent = token(w.developer, Scope::ReadApi).as_agent(true);
    let (status, body) = w.doc("SECRET-0001", "?lang=en", Some(agent.clone())).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "as the document API: {body}");
    let (status, body) = w
        .send(
            "GET",
            format!(
                "/api/v1/projects/{}/documents/SECRET-0001/machine-translation?lang=en",
                w.spec.get()
            ),
            Some(session(w.developer)),
            None,
            Some(("forge-context-audience", "agent")),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    // Internal now, translated from confidential text: withheld.
    let (status, body) = w.doc("SPEC-0001", "?lang=en", Some(agent)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["fields"][0]["state"], "withheld");
    assert!(!body.to_string().contains("login screen"), "{body}");
    w.t.drop_now().await;
}

#[tokio::test]
async fn a_persons_translation_wins_and_a_large_document_is_said_too_large() {
    let w = World::new().await;
    w.entry(
        w.spec,
        "specs/SPEC-0001.en.md",
        "Fix the login.",
        "internal",
    )
    .await;
    let (_, body) = w
        .doc("SPEC-0001", "?lang=en", Some(session(w.developer)))
        .await;
    assert_eq!(body["human"], true, "{body}");
    assert_eq!(body["fields"], serde_json::json!([]));
    w.entry(
        w.spec,
        "BIG-0001.md",
        &"ログイン画面の不具合を直します。".repeat(5000),
        "internal",
    )
    .await;
    let (_, body) = w
        .doc("BIG-0001", "?lang=en", Some(session(w.developer)))
        .await;
    assert_eq!(body["fields"][0]["state"], "too_large", "{body}");
    w.t.drop_now().await;
}

#[tokio::test]
async fn asking_for_a_document_is_a_persons_and_idempotent() {
    let w = World::new().await;
    let (status, body) = w
        .ask_doc("SPEC-0001", Some(session(w.developer)), r#"{"lang": "en"}"#)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["queued"], 1);
    let (_, again) = w
        .ask_doc("SPEC-0001", Some(session(w.developer)), r#"{"lang": "en"}"#)
        .await;
    assert_eq!(again["queued"], 0, "nothing new for the same text");
    for (who, code) in [
        (
            token(w.developer, Scope::Api).as_agent(true),
            StatusCode::FORBIDDEN,
        ),
        (token(w.developer, Scope::ReadApi), StatusCode::FORBIDDEN),
        (session(w.outsider), StatusCode::NOT_FOUND),
    ] {
        let (status, body) = w.ask_doc("SPEC-0001", Some(who), r#"{"lang": "en"}"#).await;
        assert_eq!(status, code, "{body}");
    }
    let (status, _) = w.ask_doc("SPEC-0001", None, r#"{"lang": "en"}"#).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    w.t.drop_now().await;
}

#[tokio::test]
async fn a_wiki_page_is_read_and_asked_on_the_wiki_only() {
    let w = World::new().await;
    let read = |project: ProjectId, who: Principal| {
        w.send(
            "GET",
            format!(
                "/api/v1/projects/{}/wiki/translations?path=WIKI-0001.md&lang=en",
                project.get()
            ),
            Some(who),
            None,
            None,
        )
    };
    let (status, body) = read(w.wiki, session(w.developer)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["fields"][0]["field"], "page:WIKI-0001.md");
    assert_eq!(body["fields"][0]["state"], "pending");
    w.translated("wiki_page", w.wiki, "page:WIKI-0001.md", "internal")
        .await;
    let (_, body) = read(w.wiki, session(w.developer)).await;
    assert_eq!(body["fields"][0]["body"], "Fix the login screen bug");
    let (status, _) = read(w.spec, session(w.developer)).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "not a wiki");
    let (status, _) = read(w.wiki, session(w.outsider)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let ask = |who: Principal| {
        w.send(
            "POST",
            format!(
                "/api/v1/projects/{}/wiki/translations/requests",
                w.wiki.get()
            ),
            Some(who),
            Some(r#"{"lang": "id", "path": "WIKI-0001.md"}"#),
            None,
        )
    };
    let (status, body) = ask(session(w.developer)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["queued"], 1);
    let (status, _) = ask(token(w.developer, Scope::Api).as_agent(true)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    w.t.drop_now().await;
}
