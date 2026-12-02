#![allow(clippy::expect_used, clippy::panic)]
//! The identity-api's member pages as GitStation reads them (ADR-0021
//! amendment 2026-12-02): every field, the envelope and its meta, the
//! paging, and every failure as `FG-AUTH-0032` with its reason — never a
//! value. A stand-in transport and token source; no database is touched
//! (the list is complete before anything is written). Synthetic people only.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use forge_core::portal::{ServiceToken, ServiceTokenFuture};
use forge_db::identities::{LinkAuthSources, LinkRules};
use forge_db::test_support::FreshDb;
use serde_json::{json, Value};

use super::*;
use crate::org_master::FetchFuture;

fn person(i: usize) -> Value {
    json!({
        "sub": format!("sub-{i:04}"),
        "username": format!("user{i}"),
        "displayName": format!("Synthetic {i}"),
        "email": format!("user{i}@example.test"),
        "staffId": format!("SYN{i:04}"),
        "enabled": true
    })
}

fn body(items: Vec<Value>, total: usize, page: u32, page_size: usize) -> Vec<u8> {
    json!({
        "success": true,
        "data": {"items": items},
        "error": null,
        "meta": {"total": total, "page": page, "pageSize": page_size}
    })
    .to_string()
    .into_bytes()
}

fn with(field: &str, value: Value) -> Vec<u8> {
    let mut p = person(1);
    p[field] = value;
    body(vec![p], 1, 1, 100)
}

#[test]
fn a_valid_page_is_read_field_by_field() {
    let mut off = person(2);
    off["enabled"] = json!(false);
    off["email"] = Value::Null;
    off["staffId"] = json!("");
    let page = parse_page(&body(vec![person(1), off], 2, 1, 100), 1).expect("valid");
    assert_eq!(page.total, 2);
    assert_eq!(page.page_size, 100);
    assert_eq!(
        page.people[0],
        DirectoryPerson {
            subject: "sub-0001".to_owned(),
            username: "user1".to_owned(),
            display_name: "Synthetic 1".to_owned(),
            email: Some("user1@example.test".to_owned()),
            staff_id: Some("SYN0001".to_owned()),
            enabled: true,
        }
    );
    assert!(!page.people[1].enabled);
    assert_eq!(page.people[1].email, None);
    assert_eq!(page.people[1].staff_id, None, "an empty staff id is none");
    // An empty display name is allowed (the user keeps its own).
    parse_page(&with("displayName", json!("")), 1).expect("empty name");
}

#[test]
fn every_field_and_the_envelope_are_checked() {
    for (field, value) in [
        ("sub", json!("")),
        ("sub", json!(7)),
        ("sub", json!("a\u{202E}b")),
        ("username", Value::Null),
        ("displayName", json!("x".repeat(1_001))),
        ("email", json!(true)),
        ("staffId", json!(["SYN"])),
        ("enabled", json!("yes")),
    ] {
        let why = parse_page(&with(field, value), 1).expect_err(field);
        assert_eq!(why.detail, "field", "{field}");
        assert_eq!(why.field, Some(field), "{field}");
        assert_eq!(why.index, Some(0));
    }
    for (raw, detail) in [
        (b"not json".to_vec(), "envelope"),
        (
            json!({"success": false, "data": null, "error": {"code": "X", "message": "m"}})
                .to_string()
                .into_bytes(),
            "envelope",
        ),
        (
            json!({"success": true, "data": {"items": []}})
                .to_string()
                .into_bytes(),
            "envelope",
        ),
        (body(vec![], 0, 2, 100), "page_mismatch"),
        (body(vec![], MAX_MEMBERS + 1, 1, 100), "too_many"),
        (body(vec![person(1), person(2)], 2, 1, 1), "envelope"),
        (body(vec![json!("x")], 1, 1, 100), "item"),
        (body(vec![person(1), person(1)], 2, 1, 100), "duplicate"),
    ] {
        assert_eq!(parse_page(&raw, 1).expect_err(detail).detail, detail);
    }
}

// ------------------------------------------------------------------ fetching

#[derive(Default)]
struct Tokens {
    fail: bool,
    forgotten: AtomicUsize,
}

impl ServiceTokenSource for Tokens {
    fn service_token(&self) -> ServiceTokenFuture<'_> {
        let fail = self.fail;
        Box::pin(async move {
            if fail {
                Err(ForgeError::new(ErrorCode::PortalServiceTokenUnavailable)
                    .with_context("reason", "client_rejected"))
            } else {
                Ok(ServiceToken::new("synthetic-client-token".to_owned()))
            }
        })
    }

    fn forget(&self) {
        self.forgotten.fetch_add(1, Ordering::SeqCst);
    }
}

/// Answers page N with `pages[N - 1]`; records the URLs asked for.
struct Pages {
    pages: Vec<Fetched>,
    asked: Mutex<Vec<String>>,
}

impl MasterTransport for Pages {
    fn get<'a>(&'a self, url: &'a str, token: &'a str) -> FetchFuture<'a> {
        Box::pin(async move {
            assert_eq!(token, "synthetic-client-token");
            self.asked.lock().expect("asked").push(url.to_owned());
            let page: usize = url
                .split("page=")
                .nth(1)
                .and_then(|r| r.split('&').next())
                .and_then(|n| n.parse().ok())
                .expect("page");
            self.pages
                .get(page - 1)
                .cloned()
                .unwrap_or(Fetched::Status(404))
        })
    }
}

fn make_sync(
    db: &Db,
    pages: Vec<Fetched>,
    tokens: Tokens,
) -> (MembersSync, Arc<Pages>, Arc<Tokens>) {
    let transport = Arc::new(Pages {
        pages,
        asked: Mutex::default(),
    });
    let tokens = Arc::new(tokens);
    let sync = MembersSync::new(
        db,
        MembersSource {
            members_url: "http://127.0.0.1:4200/identity/",
            app_code: "gitstation",
            issuer: "http://127.0.0.1:58080/realms/iotpf",
            policy: LinkPolicy {
                auto_link: true,
                rules: LinkRules::EmployeeNumberOnly {
                    auth_sources: LinkAuthSources::ALL,
                },
            },
            deadline: std::time::Duration::from_secs(60),
        },
        Arc::clone(&tokens) as Arc<dyn ServiceTokenSource>,
        Arc::clone(&transport) as Arc<dyn MasterTransport>,
    );
    (sync, transport, tokens)
}

#[tokio::test]
async fn every_page_is_read_until_the_total() {
    let t = FreshDb::migrated().await;
    let first: Vec<Value> = (1..=100).map(person).collect();
    // Person 100 moved to the second page while it was read: counted once.
    let second: Vec<Value> = (100..=130).map(person).collect();
    let (sync, transport, _) = make_sync(
        &t.db,
        vec![
            Fetched::Body(body(first, 130, 1, 100)),
            Fetched::Body(body(second, 130, 2, 100)),
        ],
        Tokens::default(),
    );
    let people = sync.fetch_all().await.expect("all");
    assert_eq!(people.len(), 130);
    let asked = transport.asked.lock().expect("asked").clone();
    assert_eq!(
        asked,
        [
            "http://127.0.0.1:4200/identity/api/v1/apps/gitstation/members?page=1&pageSize=100",
            "http://127.0.0.1:4200/identity/api/v1/apps/gitstation/members?page=2&pageSize=100",
        ]
    );
    // An empty list is one page.
    let (empty, transport, _) = make_sync(
        &t.db,
        vec![Fetched::Body(body(vec![], 0, 1, 100))],
        Tokens::default(),
    );
    assert!(empty.fetch_all().await.expect("empty").is_empty());
    assert_eq!(transport.asked.lock().expect("asked").len(), 1);
    t.drop_now().await;
}

fn reason_of(e: &ForgeError) -> Vec<(String, String)> {
    e.context()
        .iter()
        .map(|(k, v)| ((*k).to_owned(), v.clone()))
        .collect()
}

#[tokio::test]
async fn a_failed_fetch_writes_nothing_and_names_its_reason() {
    let t = FreshDb::migrated().await;
    let good = || Fetched::Body(body((1..=100).map(person).collect(), 150, 1, 100));
    for (second, want) in [
        (Fetched::Failed("timeout"), "reason=timeout"),
        (Fetched::Status(500), "reason=status"),
        (Fetched::Body(b"{oops".to_vec()), "reason=invalid_body"),
        (Fetched::Status(403), "status=403"),
    ] {
        let (sync, _, tokens) = make_sync(&t.db, vec![good(), second], Tokens::default());
        let e = sync.run_once(&RequestId::generate()).await.expect_err(want);
        assert_eq!(e.code(), ErrorCode::DirectorySyncFailed, "{want}: {e}");
        let text = e.to_string();
        assert!(text.contains(want), "{want}: {text}");
        assert!(text.contains("page=2"), "{text}");
        assert!(!text.contains("Synthetic"), "never a value: {text}");
        let forgot = tokens.forgotten.load(Ordering::SeqCst);
        assert_eq!(forgot, usize::from(want == "status=403"), "{want}");
    }
    let (sync, transport, _) = make_sync(
        &t.db,
        vec![good()],
        Tokens {
            fail: true,
            ..Tokens::default()
        },
    );
    let e = sync
        .run_once(&RequestId::generate())
        .await
        .expect_err("token");
    assert_eq!(e.code(), ErrorCode::DirectorySyncFailed);
    let ctx = reason_of(&e);
    assert!(
        ctx.contains(&("reason".to_owned(), "token".to_owned())),
        "{ctx:?}"
    );
    assert!(
        ctx.contains(&("detail".to_owned(), "client_rejected".to_owned())),
        "{ctx:?}"
    );
    assert!(transport.asked.lock().expect("asked").is_empty());
    // The first page was fine, yet nobody was written.
    let mut su = t.superuser().await;
    let users: i64 = sqlx::query_scalar("SELECT count(*) FROM forge.users")
        .fetch_one(&mut su)
        .await
        .expect("count");
    assert_eq!(users, 0);
    drop(su);
    t.drop_now().await;
}
