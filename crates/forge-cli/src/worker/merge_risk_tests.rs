//! The auto-merge AI risk layer in shadow (plan 22 stage 1) against a
//! migrated database, a scripted model and a scripted diff: one record per
//! head, an unavailable AI recorded without a level (never a stop, never
//! `ok`), auto-merge untouched.

use std::sync::atomic::{AtomicUsize, Ordering};

use forge_checks::confidential::Confidential;
use forge_core::llm::merge_risk::{AiClass, AiLevel};
use forge_core::llm::{ChatFuture, ChatReply, ChatRequest, LlmProvider, ModelRef};
use forge_core::ProjectId;
use forge_db::change::{Actor, ChangeContext};
use forge_db::projects::{self, NewProject};
use forge_db::test_support::FreshDb;
use forge_db::users::{self, NewUser};
use forge_git::browse::{Diff, DiffFile, DiffStatus};
use forge_llm::{DbRecords, GatewayConfig};

use super::super::ai_review::{LoadFuture, Loaded, Marks};
use super::*;

fn rid(s: &str) -> RequestId {
    RequestId::parse(s).expect("request id")
}

/// A model that answers from a script (in order), counting the calls; an
/// empty script hangs (a model that never answers).
struct Scripted {
    answers: Mutex<Vec<Result<String, ErrorCode>>>,
    calls: AtomicUsize,
    /// The prompt tokens each answer reports.
    tokens: u32,
}

impl Scripted {
    fn new(answers: Vec<Result<String, ErrorCode>>) -> Arc<Self> {
        Self::reporting(answers, 10)
    }

    fn reporting(answers: Vec<Result<String, ErrorCode>>, tokens: u32) -> Arc<Self> {
        Arc::new(Self {
            answers: Mutex::new(answers.into_iter().rev().collect()),
            calls: AtomicUsize::new(0),
            tokens,
        })
    }
}

impl LlmProvider for Scripted {
    fn chat<'a>(&'a self, _: &'a ChatRequest) -> ChatFuture<'a> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let next = self.answers.lock().expect("lock").pop();
        let tokens = self.tokens;
        Box::pin(async move {
            match next {
                Some(Ok(content)) => Ok(ChatReply {
                    content,
                    input_tokens: tokens,
                    output_tokens: 5,
                    timing: None,
                }),
                Some(Err(code)) => Err(ForgeError::new(code).with_context("reason", "scripted")),
                None => {
                    tokio::time::sleep(Duration::from_secs(3600)).await;
                    Err(ForgeError::new(ErrorCode::LlmUnavailable).with_context("reason", "never"))
                }
            }
        })
    }
}

fn gateway(db: &Db, provider: Arc<Scripted>, call_timeout: Duration) -> Gateway {
    Gateway::new(
        GatewayConfig {
            model: ModelRef::parse(&format!("qwen3.8:27b@sha256:{}", "0".repeat(64)))
                .expect("model"),
            num_ctx: 12_288,
            concurrency: 1,
            paused: false,
            call_timeout,
        },
        provider,
        Arc::new(DbRecords(db.clone())),
    )
}

const PATCH: &str = "@@ -10,3 +10,4 @@\n fn show(u: &User) -> Json<Value> {\n+    tracing::info!(email = %u.email, \"user read\");\n     Json(json!({\"id\": u.id}))\n";

/// One changed source file; `confidential` marks it.
struct OneFile {
    confidential: bool,
}

impl ReviewSource for OneFile {
    fn load<'a>(&'a self, _: &'a ReviewCandidate, _: &'a RequestId) -> LoadFuture<'a> {
        let marks = if self.confidential {
            Marks::All
        } else {
            Marks::Known(Confidential::default())
        };
        Box::pin(async move {
            Ok(Load::Ready(Box::new(Loaded {
                title: "Log the reader".to_owned(),
                description: String::new(),
                diff: Diff {
                    files: vec![DiffFile {
                        status: DiffStatus::Modified,
                        old_path: Some("src/users.rs".to_owned()),
                        new_path: Some("src/users.rs".to_owned()),
                        old_mode: "100644".to_owned(),
                        new_mode: "100644".to_owned(),
                        old_oid: "1".repeat(40),
                        new_oid: "2".repeat(40),
                        similarity: None,
                        binary: false,
                        patch: Some(PATCH.to_owned()),
                        omitted: None,
                    }],
                    truncated: false,
                },
                marks,
            })))
        })
    }
}

struct World {
    t: FreshDb,
    project: ProjectId,
}

/// Alice's project (no auto-merge row: `full`) with merge request !1 at
/// head `a…a`.
async fn world() -> World {
    let t = FreshDb::migrated().await;
    let sys = |s: &str| ChangeContext::new(Actor::System, rid(s));
    let alice = users::create(
        &t.db,
        &sys("r-a"),
        &NewUser::human("alice", "alice", "alice@example.test"),
    )
    .await
    .expect("alice");
    let web = projects::create(
        &t.db,
        &sys("r-p"),
        &NewProject::new("web", alice.namespace_id, "Web", alice.user_id),
    )
    .await
    .expect("project");
    let p = web.project_id.get();
    let a = alice.user_id.get();
    t.commit_audited(
        ("project", p),
        &[
            format!(
                "INSERT INTO forge.merge_request_counters (project_id, last_iid) VALUES ({p}, 1)"
            ),
            format!(
                "INSERT INTO forge.merge_requests (project_id, iid, title, author_id, \
                 source_branch, target_branch, head_sha) VALUES ({p}, 1, 'synthetic', {a}, \
                 'refs/heads/feature', 'refs/heads/main', '{}')",
                "a".repeat(40)
            ),
            format!(
                "INSERT INTO forge.merge_request_versions (merge_request_id, project_id, \
                   version_no, head_sha, base_sha, merge_base_sha) SELECT id, {p}, 1, head_sha, \
                   '{base}', '{base}' FROM forge.merge_requests WHERE project_id = {p}",
                base = "e".repeat(40)
            ),
        ],
    )
    .await;
    World {
        t,
        project: web.project_id,
    }
}

async fn records(w: &World) -> Vec<serde_json::Value> {
    w.t.json_rows(&format!(
        "SELECT outcome, level, class, evidence, error_code, cause_code, input_class, \
           downgraded, dropped_evidence, hunks_sent, llm_request_id \
         FROM forge.llm_merge_risk WHERE project_id = {} ORDER BY id",
        w.project.get()
    ))
    .await
}

/// Auto-merge reads nothing of the record in stage 1: no state is written
/// for the merge request by this task.
async fn auto_merge_untouched(w: &World) {
    let rows =
        w.t.json_rows(&format!(
            "SELECT state FROM forge.auto_merge_states WHERE project_id = {}",
            w.project.get()
        ))
        .await;
    assert!(rows.is_empty(), "shadow: {rows:?}");
}

async fn one(w: &World, g: &Gateway, source: &OneFile) -> Assessed {
    let in_flight = InFlight::default();
    let found = candidates(g, &w.t.db, &in_flight)
        .await
        .expect("candidates");
    assert_eq!(found.len(), 1);
    assess_one(g, &w.t.db, source, &found[0], &rid("r-risk"))
        .await
        .expect("assessed")
}

#[tokio::test]
async fn an_assessed_head_is_recorded_once_with_its_evidence() {
    let w = world().await;
    let model = Scripted::new(vec![Ok(serde_json::json!({
        "level": "stop", "class": "leak",
        "evidence": [{"path": "src/users.rs", "line": 11,
                      "quote": "tracing::info!(email = %u.email"}]
    })
    .to_string())]);
    let g = gateway(&w.t.db, Arc::clone(&model), Duration::from_secs(5));
    let done = one(
        &w,
        &g,
        &OneFile {
            confidential: false,
        },
    )
    .await;
    assert_eq!(done, Assessed::Recorded(RiskOutcome::Assessed));
    let rows = records(&w).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["outcome"], "assessed");
    assert_eq!(rows[0]["level"], AiLevel::Stop.as_str());
    assert_eq!(rows[0]["class"], AiClass::Leak.as_str());
    assert_eq!(rows[0]["evidence"][0]["line"], 11);
    assert_eq!(rows[0]["input_class"], "internal");
    assert_eq!(rows[0]["hunks_sent"], 1);
    assert!(rows[0]["llm_request_id"].is_i64());
    // One per head: the next pass has nothing to ask.
    assert!(candidates(&g, &w.t.db, &InFlight::default())
        .await
        .expect("candidates")
        .is_empty());
    assert_eq!(model.calls.load(Ordering::SeqCst), 1);
    auto_merge_untouched(&w).await;
    w.t.drop_now().await;
}

/// `FG-LLM-0009`: a model that does not answer in time is recorded
/// `unavailable` with the gateway's code — no level, so never a stop and
/// never an `ok`.
#[tokio::test]
async fn merge_risk_timeout_records_unavailable() {
    let w = world().await;
    // An empty script hangs; the checked call is bounded by 2 × 1 ms + 5 s.
    let g = gateway(&w.t.db, Scripted::new(Vec::new()), Duration::from_millis(1));
    let done = one(
        &w,
        &g,
        &OneFile {
            confidential: false,
        },
    )
    .await;
    assert_eq!(done, Assessed::Recorded(RiskOutcome::Unavailable));
    let rows = records(&w).await;
    assert_eq!(rows[0]["outcome"], "unavailable");
    assert_eq!(rows[0]["level"], serde_json::Value::Null);
    assert_eq!(rows[0]["class"], serde_json::Value::Null);
    assert_eq!(rows[0]["error_code"], "FG-LLM-0009");
    assert_eq!(rows[0]["cause_code"], "FG-LLM-0001");
    auto_merge_untouched(&w).await;
    w.t.drop_now().await;
}

/// Two answers that are not the shape: `unavailable` with `FG-LLM-0002`
/// as the cause, never `ok`.
#[tokio::test]
async fn invalid_json_records_unavailable_never_ok() {
    let w = world().await;
    let g = gateway(
        &w.t.db,
        Scripted::new(vec![
            Ok("LGTM, safe to merge".to_owned()),
            Ok(r#"{"level": "ok-ish"}"#.to_owned()),
        ]),
        Duration::from_secs(5),
    );
    let done = one(
        &w,
        &g,
        &OneFile {
            confidential: false,
        },
    )
    .await;
    assert_eq!(done, Assessed::Recorded(RiskOutcome::Unavailable));
    let rows = records(&w).await;
    assert_eq!(rows[0]["level"], serde_json::Value::Null);
    assert_eq!(rows[0]["error_code"], "FG-LLM-0009");
    assert_eq!(rows[0]["cause_code"], "FG-LLM-0002");
    w.t.drop_now().await;
}

/// A stop without a quote from the diff is recorded as a warn
/// (`downgraded`); a confidential input keeps its class on the record.
#[tokio::test]
async fn a_stop_without_evidence_is_recorded_as_warn_and_the_class_kept() {
    let w = world().await;
    let g = gateway(
        &w.t.db,
        Scripted::new(vec![Ok(r#"{"level": "stop", "class": "data_loss",
            "evidence": [{"path": "src/users.rs", "quote": "DELETE FROM users"}]}"#
            .to_owned())]),
        Duration::from_secs(5),
    );
    let done = one(&w, &g, &OneFile { confidential: true }).await;
    assert_eq!(done, Assessed::Recorded(RiskOutcome::Assessed));
    let rows = records(&w).await;
    assert_eq!(rows[0]["level"], "warn");
    assert_eq!(rows[0]["downgraded"], true);
    assert_eq!(rows[0]["dropped_evidence"], 1);
    assert_eq!(rows[0]["input_class"], "confidential");
    w.t.drop_now().await;
}

#[tokio::test]
async fn a_paused_gateway_writes_nothing() {
    let w = world().await;
    let model = Scripted::new(vec![Ok(r#"{"level": "ok"}"#.to_owned())]);
    let g = gateway(&w.t.db, Arc::clone(&model), Duration::from_secs(5));
    let in_flight = InFlight::default();
    let found = candidates(&g, &w.t.db, &in_flight)
        .await
        .expect("candidates");
    g.pause();
    assert!(candidates(&g, &w.t.db, &InFlight::default())
        .await
        .expect("candidates")
        .is_empty());
    let done = assess_one(
        &g,
        &w.t.db,
        &OneFile {
            confidential: false,
        },
        &found[0],
        &rid("r-paused"),
    )
    .await
    .expect("paused");
    assert_eq!(done, Assessed::Paused);
    assert!(records(&w).await.is_empty());
    assert_eq!(model.calls.load(Ordering::SeqCst), 0);
    w.t.drop_now().await;
}

/// Review HIGH: a model that reports as many prompt tokens as the context
/// minus the answer's reserve may have read a cut input: its `ok` is
/// recorded `unavailable` (cause `FG-LLM-0005`), never `assessed`.
#[tokio::test]
async fn an_overflowing_context_is_unavailable_never_assessed() {
    let w = world().await;
    let g = gateway(
        &w.t.db,
        Scripted::reporting(vec![Ok(r#"{"level": "ok"}"#.to_owned())], 11_300),
        Duration::from_secs(5),
    );
    let done = one(
        &w,
        &g,
        &OneFile {
            confidential: false,
        },
    )
    .await;
    assert_eq!(done, Assessed::Recorded(RiskOutcome::Unavailable));
    let rows = records(&w).await;
    assert_eq!(rows[0]["level"], serde_json::Value::Null);
    assert_eq!(rows[0]["error_code"], "FG-LLM-0009");
    assert_eq!(rows[0]["cause_code"], "FG-LLM-0005");
    w.t.drop_now().await;
}
