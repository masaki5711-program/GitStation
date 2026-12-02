#![allow(clippy::expect_used, clippy::panic)]
//! The `directory_sync` task against a local stand-in of the PFS
//! identity-api (a real HTTP server on 127.0.0.1, the production
//! transport) and a migrated database (ADR-0021 amendment 2026-12-02): a
//! listed person becomes a searchable user with the service token; a
//! timeout or a server error writes nobody, backs off and is recorded for
//! doctor; refused people are logged once per change of the counts; the
//! configuration builds the task only when enabled. Synthetic people only.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use forge_core::config::{load, Env};
use forge_core::portal::{ServiceToken, ServiceTokenFuture, ServiceTokenSource};
use forge_core::RequestId;
use forge_db::identities::{LinkAuthSources, LinkPolicy, LinkRules};
use forge_db::test_support::FreshDb;
use forge_errors::ErrorCode;
use forge_integ::org_master::{HttpMasterTransport, MasterTransport};
use forge_integ::portal_members::{MembersSource, MembersSync};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;

#[derive(Clone)]
enum Answer {
    Json(u16, String),
    /// Accept, read the request and never answer (a timeout).
    Hang,
}

/// The identity-api stand-in: one answer for every request, the bearer
/// tokens and request targets recorded.
struct IdentityApi {
    origin: String,
    answer: Arc<Mutex<Answer>>,
    tokens: Arc<Mutex<Vec<String>>>,
    targets: Arc<Mutex<Vec<String>>>,
}

impl IdentityApi {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let answer = Arc::new(Mutex::new(Answer::Json(404, "{}".to_owned())));
        let tokens: Arc<Mutex<Vec<String>>> = Arc::default();
        let targets: Arc<Mutex<Vec<String>>> = Arc::default();
        let (script, seen, asked) = (
            Arc::clone(&answer),
            Arc::clone(&tokens),
            Arc::clone(&targets),
        );
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let (script, seen, asked) =
                    (Arc::clone(&script), Arc::clone(&seen), Arc::clone(&asked));
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let head = String::from_utf8_lossy(&buf).into_owned();
                    if let Some(target) = head.split_whitespace().nth(1) {
                        asked.lock().expect("targets").push(target.to_owned());
                    }
                    for line in head.lines() {
                        if let Some(v) = line
                            .strip_prefix("authorization: Bearer ")
                            .or_else(|| line.strip_prefix("Authorization: Bearer "))
                        {
                            seen.lock().expect("tokens").push(v.trim().to_owned());
                        }
                    }
                    let answer = script.lock().expect("script").clone();
                    match answer {
                        Answer::Hang => tokio::time::sleep(Duration::from_secs(30)).await,
                        Answer::Json(status, body) => {
                            let reply = format!(
                                "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\n\
                                 content-length: {}\r\nconnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = stream.write_all(reply.as_bytes()).await;
                        }
                    }
                });
            }
        });
        Self {
            origin: format!("http://127.0.0.1:{port}"),
            answer,
            tokens,
            targets,
        }
    }

    fn answer(&self, answer: Answer) {
        *self.answer.lock().expect("script") = answer;
    }
}

#[derive(Default)]
struct Tokens {
    forgotten: AtomicUsize,
}

impl ServiceTokenSource for Tokens {
    fn service_token(&self) -> ServiceTokenFuture<'_> {
        Box::pin(async { Ok(ServiceToken::new("synthetic-client-token".to_owned())) })
    }

    fn forget(&self) {
        self.forgotten.fetch_add(1, Ordering::SeqCst);
    }
}

fn members(people: &[(&str, Option<&str>, &str)]) -> Answer {
    let items: Vec<_> = people
        .iter()
        .map(|(sub, staff, name)| {
            json!({"sub": sub, "username": format!("u-{sub}"), "displayName": name,
                   "email": format!("{sub}@example.test"), "staffId": staff, "enabled": true})
        })
        .collect();
    let total = items.len();
    Answer::Json(
        200,
        json!({"success": true, "data": {"items": items}, "error": null,
               "meta": {"total": total, "page": 1, "pageSize": 100}})
        .to_string(),
    )
}

struct World {
    t: FreshDb,
    api: IdentityApi,
    tokens: Arc<Tokens>,
    sync: MembersSync,
}

impl World {
    async fn new() -> Self {
        Self::with_deadline(Duration::from_secs(60)).await
    }

    async fn with_deadline(deadline: Duration) -> Self {
        let t = FreshDb::migrated().await;
        let api = IdentityApi::start().await;
        let tokens = Arc::new(Tokens::default());
        let transport: Arc<dyn MasterTransport> = Arc::new(
            HttpMasterTransport::with_ca_key(
                None,
                Duration::from_millis(800),
                "auth.directory.ca_file",
            )
            .expect("transport"),
        );
        let sync = MembersSync::new(
            &t.db,
            MembersSource {
                members_url: &api.origin,
                app_code: "gitstation",
                issuer: "http://127.0.0.1:58080/realms/iotpf",
                policy: LinkPolicy {
                    auto_link: true,
                    rules: LinkRules::EmployeeNumberOnly {
                        auth_sources: LinkAuthSources::ALL,
                    },
                },
                deadline,
            },
            Arc::clone(&tokens) as Arc<dyn ServiceTokenSource>,
            transport,
        );
        Self {
            t,
            api,
            tokens,
            sync,
        }
    }

    async fn users(&self) -> usize {
        self.t
            .json_rows("SELECT username FROM forge.users")
            .await
            .len()
    }
}

fn lane() -> Lane {
    Lane::new(Duration::from_secs(600))
}

#[tokio::test]
async fn a_listed_person_is_searchable_after_one_run() {
    let w = World::new().await;
    w.api
        .answer(members(&[("sub-ren", Some("SYN0201"), "Ren Synthetic")]));
    let mut lane = lane();
    let stepped = lane.step(&w.t.db, &w.sync).await;
    assert!(stepped.ok, "{stepped:?}");
    assert_eq!(stepped.delay, Duration::from_secs(600));
    assert_eq!(stepped.done.as_ref().map(|d| d.created), Some(1));
    let found = forge_db::users::search(&w.t.db, "Ren")
        .await
        .expect("search");
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].username, "syn0201");
    assert_eq!(
        w.api.targets.lock().expect("targets").as_slice(),
        ["/api/v1/apps/gitstation/members?page=1&pageSize=100"]
    );
    assert!(w
        .api
        .tokens
        .lock()
        .expect("tokens")
        .iter()
        .all(|t| t == "synthetic-client-token"));
    let h = forge_db::identities::directory::health(&w.t.db)
        .await
        .expect("health")
        .expect("row");
    assert_eq!((h.members, h.failures), (1, 0));
    w.t.drop_now().await;
}

#[tokio::test]
async fn a_failing_identity_api_writes_nobody_backs_off_and_is_recorded() {
    let w = World::new().await;
    let mut lane = lane();
    w.api.answer(Answer::Hang);
    let first = lane.step(&w.t.db, &w.sync).await;
    assert!(!first.ok && first.logged, "{first:?}");
    assert_eq!(first.delay, Duration::from_secs(60));
    let h = forge_db::identities::directory::health(&w.t.db)
        .await
        .expect("health")
        .expect("row");
    assert_eq!(h.last_error_code.as_deref(), Some("FG-AUTH-0032"));
    assert_eq!(h.last_reason.as_deref(), Some("timeout"));
    assert_eq!(h.success_age_secs, None);

    w.api
        .answer(Answer::Json(500, r#"{"success":false}"#.to_owned()));
    let second = lane.step(&w.t.db, &w.sync).await;
    assert!(!second.ok && second.logged, "a changed failure is logged");
    assert_eq!(second.delay, Duration::from_secs(120));
    w.api
        .answer(Answer::Json(401, r#"{"success":false}"#.to_owned()));
    let e = w
        .sync
        .run_once(&RequestId::generate())
        .await
        .expect_err("refused");
    assert_eq!(e.code(), ErrorCode::DirectorySyncFailed);
    assert!(e.to_string().contains("status=401"), "{e}");
    assert_eq!(w.tokens.forgotten.load(Ordering::SeqCst), 1);
    assert_eq!(w.users().await, 0, "nobody was written");
    w.t.drop_now().await;
}

#[tokio::test]
async fn refused_people_are_logged_once_per_change_of_the_counts() {
    let w = World::new().await;
    let mut lane = lane();
    w.api.answer(members(&[
        ("sub-a", None, "A"),
        ("sub-b", Some("SYN0202"), "B"),
    ]));
    let first = lane.step(&w.t.db, &w.sync).await;
    assert!(first.ok && first.skips_logged, "{first:?}");
    let second = lane.step(&w.t.db, &w.sync).await;
    assert!(second.ok && !second.skips_logged, "same counts: not again");
    w.api.answer(members(&[
        ("sub-a", None, "A"),
        ("sub-c", None, "C"),
        ("sub-b", Some("SYN0202"), "B"),
    ]));
    let third = lane.step(&w.t.db, &w.sync).await;
    assert!(third.skips_logged, "the counts changed");
    assert_eq!(
        third
            .done
            .as_ref()
            .and_then(|d| d.skipped.get("employee_number_missing").copied()),
        Some(2)
    );
    let h = forge_db::identities::directory::health(&w.t.db)
        .await
        .expect("health")
        .expect("row");
    assert_eq!((h.members, h.skipped), (3, 2));
    w.t.drop_now().await;
}

#[test]
fn the_task_exists_only_when_enabled() {
    let off = load(None, &Env::from_pairs([])).expect("config");
    assert!(!off.auth.directory.enabled);
    // Enabled without the sign-in is refused at load.
    let refused = load(
        None,
        &Env::from_pairs([
            ("FORGE_AUTH_DIRECTORY_ENABLED", "true"),
            ("FORGE_AUTH_DIRECTORY_MEMBERS_URL", "http://127.0.0.1:4200"),
        ]),
    )
    .expect_err("needs auth.oidc");
    assert_eq!(refused.code(), ErrorCode::ConfigInvalid);
    assert!(refused.to_string().contains("needs_auth_oidc"), "{refused}");
}

#[tokio::test]
async fn a_run_never_outlasts_its_deadline() {
    // The transport's own timeout (800 ms) is longer than the run's bound.
    let w = World::with_deadline(Duration::from_millis(300)).await;
    w.api.answer(Answer::Hang);
    let e = w
        .sync
        .run_once(&RequestId::generate())
        .await
        .expect_err("deadline");
    assert_eq!(e.code(), ErrorCode::DirectorySyncFailed);
    assert!(e.to_string().contains("reason=deadline"), "{e}");
    assert_eq!(w.users().await, 0);
    w.t.drop_now().await;
}
