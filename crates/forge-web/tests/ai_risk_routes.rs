//! Plan 22 stage 1 (ADR-0017 Amendment 2026-12-02): `GET
//! …/merge-requests/{iid}/ai-risk` — the auto-merge AI risk layer's record,
//! in shadow, read like the merge request (`MergeRequestRead`: allowed for a
//! member reading it and a read-only token, refused for a Guest of a
//! private project and as absent for an outsider, 401 anonymous); a
//! confidential record's detail is withheld from agents; an unavailable
//! record says "AI 未評価" and never a level. Synthetic data.

#![allow(clippy::expect_used, clippy::panic)] // tests may fail loudly

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use forge_auth::{AccountKind, Credential, Principal, Role, Scope};
use forge_core::act_as::ActAsKeys;
use forge_core::{ProjectId, RequestId, UserId};
use forge_db::change::{Actor, ChangeContext};
use forge_db::projects::{self, NewProject};
use forge_db::test_support::FreshDb;
use forge_db::users::{self, NewUser};
use forge_web::{AppConfig, AppState, Lookups};
use http_body_util::BodyExt;
use serde_json::Value;
use tower::ServiceExt;

/// The act-as keys of the synthetic kanflow integration.
const KEYS: &str = "1:BwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyAhIiMkJSY= active";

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

fn read_token(user: UserId) -> Principal {
    Principal::authenticated(
        user,
        false,
        true,
        Credential::Token(vec![Scope::ReadApi]),
        AccountKind::Human,
    )
}

struct World {
    t: FreshDb,
    owner: UserId,
    developer: UserId,
    outsider: UserId,
    guest: UserId,
    web: ProjectId,
    mr: i64,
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
                     source_branch, target_branch, head_sha) VALUES ({p}, 1, 'synthetic', {}, \
                     'refs/heads/feature', 'refs/heads/main', '{}')",
                    owner.user_id.get(),
                    "a".repeat(40)
                ),
            ],
        )
        .await;
        let mr = t
            .json_rows("SELECT id FROM forge.merge_requests")
            .await
            .first()
            .and_then(|r| r["id"].as_i64())
            .expect("mr");
        Self {
            t,
            owner: owner.user_id,
            developer: developer.user_id,
            outsider: outsider.user_id,
            guest: guest.user_id,
            web: web.project_id,
            mr,
        }
    }

    /// A record for head `head` (the character repeated): `cols` and their
    /// `vals` besides the merge request, project, head, version and request.
    async fn record(&self, head: char, cols: &str, vals: &str) {
        self.t
            .exec_superuser(&format!(
                "INSERT INTO forge.llm_merge_risk (merge_request_id, project_id, head_sha,                    prompt_version, request_id, {cols}) VALUES ({}, {}, '{}', 1, 'req-risk', {vals})",
                self.mr,
                self.web.get(),
                head.to_string().repeat(40)
            ))
            .await;
    }

    async fn assessed(&self, head: char, class: &str) {
        self.record(
            head,
            "outcome, level, class, evidence, input_class, hunks_sent, model",
            &format!(
                "'assessed', 'stop', 'leak',                  '[{{\"path\": \"src/users.rs\", \"line\": 11, \"quote\": \"info!(email = %u.email\"}}]',                  '{class}', 1, 'qwen3.8:27b'"
            ),
        )
        .await;
    }

    async fn get(&self, who: Principal, header: Option<(&str, &str)>) -> (StatusCode, Value) {
        let headers: Vec<(&str, &str)> = header.into_iter().collect();
        self.send(Some(who), &headers).await
    }

    /// `who`: a person injected as the request's principal; `None`: the
    /// request authenticates itself (a real bearer token in `headers`).
    async fn send(&self, who: Option<Principal>, headers: &[(&str, &str)]) -> (StatusCode, Value) {
        let mut builder = Request::builder().method("GET").uri(format!(
            "/api/v1/projects/{}/merge-requests/1/ai-risk",
            self.web.get()
        ));
        for (k, v) in headers {
            builder = builder.header(*k, *v);
        }
        let mut req = builder.body(Body::empty()).expect("request");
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
        .with_review(forge_review::Review::new(
            self.t.db.clone(),
            Arc::new(NoBranches),
        ))
        // The integration binding of the act-as case.
        .with_hosting(forge_hosting::Hosting::new(self.t.db.clone()))
        .with_act_as(forge_integ::ActAs::new(
            self.t.db.clone(),
            Some(ActAsKeys::parse(KEYS).expect("keys")),
        ));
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

#[tokio::test]
async fn a_record_is_shown_as_shadow_with_its_evidence() {
    let w = World::new().await;
    let (status, none) = w.get(session(w.developer), None).await;
    assert_eq!(status, StatusCode::OK, "{none}");
    assert_eq!(none["record"]["state"], "none");
    assert_eq!(none["record"]["shadow"], true);
    w.assessed('a', "internal").await;
    let (status, shown) = w.get(session(w.developer), None).await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    let r = &shown["record"];
    assert_eq!(r["state"], "shown");
    assert_eq!(r["outcome"], "assessed");
    assert_eq!(r["level"], "stop");
    assert_eq!(r["class"], "leak");
    assert_eq!(r["evidence"][0]["line"], 11);
    assert_eq!(r["stale"], false);
    assert_eq!(r["note"], Value::Null);
    assert!(r["label"].as_str().expect("label").contains("影の記録"));
    // A read-only token reads it too (as the merge request).
    let (status, _) = w.get(read_token(w.developer), None).await;
    assert_eq!(status, StatusCode::OK);
    w.t.drop_now().await;
}

#[tokio::test]
async fn an_unavailable_record_says_not_assessed_and_has_no_level() {
    let w = World::new().await;
    w.record(
        'b',
        "outcome, input_class, error_code, cause_code",
        "'unavailable', 'internal', 'FG-LLM-0009', 'FG-LLM-0001'",
    )
    .await;
    let (status, body) = w.get(session(w.developer), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let r = &body["record"];
    assert_eq!(r["outcome"], "unavailable");
    assert_eq!(r["note"], "AI 未評価");
    assert_eq!(r["level"], Value::Null);
    assert_eq!(r["error_code"], "FG-LLM-0009");
    assert_eq!(r["cause_code"], "FG-LLM-0001");
    // Made for head b…b; the merge request is at a…a.
    assert_eq!(r["stale"], true);
    w.t.drop_now().await;
}

#[tokio::test]
async fn a_confidential_record_is_read_by_people_and_withheld_from_agents() {
    let w = World::new().await;
    w.assessed('a', "confidential").await;
    let (status, person) = w.get(session(w.developer), None).await;
    assert_eq!(status, StatusCode::OK, "{person}");
    assert_eq!(person["record"]["state"], "shown");
    assert_eq!(person["record"]["level"], "stop");
    for (who, header) in [
        (read_token(w.developer).as_agent(true), None),
        (
            read_token(w.developer),
            Some(("forge-context-audience", "agent")),
        ),
    ] {
        let (status, agent) = w.get(who, header).await;
        assert_eq!(status, StatusCode::OK, "{agent}");
        let r = &agent["record"];
        assert_eq!(r["state"], "withheld");
        assert_eq!(r["note"], "機密の入力のため表示しません");
        assert_eq!(r["outcome"], "assessed");
        assert_eq!(r["level"], Value::Null);
        assert_eq!(r["class"], Value::Null);
        assert_eq!(r["evidence"], serde_json::json!([]));
        assert!(!agent.to_string().contains("u.email"), "{agent}");
    }
    w.t.drop_now().await;
}

/// The permission matrix rows of the route (`MergeRequestRead`): a Guest
/// of the private project is refused (403 with the request id), an
/// outsider sees nothing (404), anonymous is 401.
#[tokio::test]
async fn a_guest_an_outsider_and_anonymous_are_refused() {
    let w = World::new().await;
    w.assessed('a', "internal").await;
    let (status, guest) = w.get(session(w.guest), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{guest}");
    assert!(guest["request_id"].is_string(), "{guest}");
    assert!(guest.get("record").is_none(), "{guest}");
    let (status, outsider) = w.get(session(w.outsider), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{outsider}");
    assert!(!outsider.to_string().contains("leak"));
    let (status, _) = w.get(Principal::anonymous(), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    w.t.drop_now().await;
}

/// Review MEDIUM (authz): a confidential record read through act-as (a
/// service account acting for the developer) gives the outcome and the time
/// only — acting for a person is a tool, not the person.
#[tokio::test]
async fn a_confidential_record_read_through_act_as_is_withheld() {
    let w = World::new().await;
    w.assessed('a', "confidential").await;
    let sa = forge_db::service_accounts::create(
        &w.t.db,
        &ctx("req-sa"),
        &forge_db::service_accounts::NewServiceAccount {
            username: "kanflow-sync".to_owned(),
            display_name: "kanflow".to_owned(),
            owner: w.developer,
            purpose: "synthetic act-as caller".to_owned(),
        },
        w.developer,
    )
    .await
    .expect("sa")
    .user_id;
    let integration = forge_db::integrations::create(
        &w.t.db,
        &ctx("req-int"),
        &forge_db::integrations::NewIntegration {
            kind: forge_core::IntegrationKind::Kanflow,
            service_account: sa,
            event_types: None,
        },
        w.developer,
    )
    .await
    .expect("integration");
    // The project is bound to the integration (an unbound project is
    // absent to act-as whoever the person is).
    let mut bind = Request::builder()
        .method("PUT")
        .uri(format!(
            "/api/v1/projects/{}/integration-bindings/{}",
            w.web.get(),
            integration.get()
        ))
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::json!({"external_project_id": "KF-1"}).to_string(),
        ))
        .expect("bind");
    bind.extensions_mut().insert(session(w.owner));
    let (status, bound) = w.call(bind).await;
    assert!(status.is_success(), "{status} {bound}");
    let kanflow = forge_db::tokens::issue_for_service_account(
        &w.t.db,
        &ctx("req-token"),
        &forge_db::tokens::NewToken {
            user: sa,
            name: "kanflow".to_owned(),
            scopes: vec![Scope::ReadApi, Scope::ActAs],
            expires_in: None,
            is_agent: false,
        },
        w.developer,
    )
    .await
    .expect("token")
    .token
    .reveal();
    let auth = format!("Bearer {kanflow}");
    let act_as = format!("user:{}", w.developer.get());
    let (status, body) = w
        .send(
            None,
            &[
                ("authorization", auth.as_str()),
                ("forge-act-as", act_as.as_str()),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let r = &body["record"];
    assert_eq!(r["state"], "withheld", "{body}");
    assert_eq!(r["outcome"], "assessed");
    assert!(r["created_at"].is_string());
    assert_eq!(r["level"], Value::Null);
    assert_eq!(r["class"], Value::Null);
    assert_eq!(r["evidence"], serde_json::json!([]));
    assert!(!body.to_string().contains("u.email"), "{body}");
    w.t.drop_now().await;
}
