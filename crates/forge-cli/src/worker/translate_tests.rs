//! The content translation task against a migrated database, a scripted
//! model and a scripted `/api/ps` (plan 23): a due job is translated chunk
//! by chunk, an edit starts it over, a refused answer retries it, a model
//! that is not loaded holds it, and a confidential source keeps its class.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use forge_core::llm::{ChatFuture, ChatReply, ChatRequest, LlmProvider};
use forge_core::ProjectId;
use forge_db::change::{Actor, ChangeContext};
use forge_db::projects::{self, NewProject};
use forge_db::test_support::FreshDb;
use forge_db::users::{self, NewUser};
use forge_llm::ollama::{Resident, ResidentFuture};
use forge_llm::{DbRecords, GatewayConfig};

use super::*;

fn rid(s: &str) -> RequestId {
    RequestId::parse(s).expect("request id")
}

fn digest() -> String {
    "0".repeat(64)
}

fn model() -> ModelRef {
    ModelRef::parse(&format!("qwen3.8:27b@sha256:{}", digest())).expect("model")
}

/// Answers from a script (in order), counting the calls.
struct Scripted {
    answers: Mutex<Vec<String>>,
    calls: AtomicUsize,
}

impl Scripted {
    fn new(answers: &[&str]) -> Arc<Self> {
        Arc::new(Self {
            answers: Mutex::new(answers.iter().rev().map(|a| (*a).to_owned()).collect()),
            calls: AtomicUsize::new(0),
        })
    }
}

impl LlmProvider for Scripted {
    fn chat<'a>(&'a self, request: &'a ChatRequest) -> ChatFuture<'a> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            assert_eq!(
                request.num_predict,
                Some(1600),
                "the idle tier bounds the answer"
            );
            assert_eq!(request.num_ctx, 12_288, "the configured context: no reload");
            let next = self.answers.lock().expect("lock").pop();
            match next {
                Some(content) => Ok(ChatReply {
                    content,
                    input_tokens: 10,
                    output_tokens: 5,
                    timing: None,
                }),
                None => Err(ForgeError::new(ErrorCode::LlmUnavailable)
                    .with_context("reason", "script_empty")),
            }
        })
    }
}

/// `/api/ps`: the configured model, or nothing.
struct Ps(bool);

impl ResidentProbe for Ps {
    fn resident<'a>(&'a self, _model: &'a str) -> ResidentFuture<'a> {
        let loaded = self.0;
        Box::pin(async move {
            Ok(loaded.then(|| Resident {
                digest: Some(digest()),
                context_length: Some(12_288),
            }))
        })
    }
}

/// A source with a fixed class (the confidential case).
struct Fixed(String, InputClass);

impl Sources for Fixed {
    fn text<'a>(&'a self, _job: &'a Job) -> SourceFuture<'a> {
        let out = Some((self.0.clone(), self.1)); // clone: the answer owns it
        Box::pin(async move { Ok(out) })
    }
}

struct World {
    t: FreshDb,
    project: ProjectId,
    mr: MergeRequestId,
}

async fn world(title: &str) -> World {
    let t = FreshDb::migrated().await;
    let sys = |s: &str| ChangeContext::new(Actor::System, rid(s));
    let alice = users::create(
        &t.db,
        &sys("r-a"),
        &NewUser::human("alice", "alice", "alice@example.test"),
    )
    .await
    .expect("alice");
    let created = projects::create(
        &t.db,
        &sys("r-p"),
        &NewProject::new("tr", alice.namespace_id, "tr", alice.user_id),
    )
    .await
    .expect("project");
    let p = created.project_id.get();
    t.commit_audited(
        ("project", p),
        &[
            format!(
                "INSERT INTO forge.merge_request_counters (project_id, last_iid) VALUES ({p}, 1)"
            ),
            format!(
                "INSERT INTO forge.merge_requests (project_id, iid, title, author_id, \
                   source_branch, target_branch, head_sha) VALUES ({p}, 1, '{title}', {a}, \
                   'refs/heads/f1', 'refs/heads/main', '{h}')",
                a = alice.user_id.get(),
                h = "a".repeat(40)
            ),
        ],
    )
    .await;
    let rows = t
        .json_rows(&format!(
            "SELECT id FROM forge.merge_requests WHERE project_id = {p}"
        ))
        .await;
    let mr = MergeRequestId::new(rows[0]["id"].as_i64().expect("id"));
    World {
        t,
        project: created.project_id,
        mr,
    }
}

fn settings() -> Settings {
    let mut cfg = TranslateConfig {
        enabled: true,
        languages: vec![Lang::En],
        ..TranslateConfig::default()
    };
    // The test runs by day with Kanflow idle; no rest between calls.
    cfg.duty_day_percent = 100;
    cfg.quiet_after = Duration::ZERO;
    Settings {
        cfg,
        time_zone: "UTC".to_owned(),
        model: model(),
        num_ctx: 12_288,
    }
}

fn translator(w: &World, provider: Arc<Scripted>, loaded: bool) -> Translator {
    let gateway = Gateway::new(
        GatewayConfig {
            model: model(),
            num_ctx: 12_288,
            concurrency: 1,
            paused: false,
            call_timeout: Duration::from_secs(60),
        },
        provider,
        Arc::new(DbRecords(w.t.db.clone())),
    );
    Translator::new(
        gateway,
        w.t.db.clone(),
        Arc::new(Ps(loaded)),
        Arc::new(DbSources {
            db: w.t.db.clone(),
            wiki: None,
        }),
        settings(),
    )
}

const TITLE: &str = "ログイン画面の不具合を直します";
const GOOD: &str = r#"{"text": "Fix the login screen bug"}"#;

async fn jobs(w: &World) -> Vec<Job> {
    store::jobs_of(&w.t.db, JobKind::MergeRequest, w.mr.get(), Lang::En)
        .await
        .expect("jobs")
}

#[tokio::test]
async fn an_on_demand_job_is_translated_and_cached() {
    let w = world(TITLE).await;
    let provider = Scripted::new(&[GOOD]);
    let mut t = translator(&w, provider.clone(), true);
    store::enqueue_merge_request(&w.t.db, w.mr, &[Lang::En], Origin::OnDemand, None)
        .await
        .expect("enqueued");
    // The empty description is skipped; the title waits.
    let title = jobs(&w)
        .await
        .into_iter()
        .find(|j| j.field == "title")
        .expect("title");
    assert!(title.on_demand);
    assert_eq!(t.step(&rid("r-1")).await.expect("step"), Step::Worked);
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    assert_eq!(t.step(&rid("r-2")).await.expect("step"), Step::Worked);
    let title = jobs(&w)
        .await
        .into_iter()
        .find(|j| j.field == "title")
        .expect("title");
    assert_eq!(title.state, JobState::Done);
    let rows = store::chunk_rows(
        &w.t.db,
        &[translate::sha256_hex(TITLE)],
        Lang::En,
        translate::PROMPT_VERSION,
    )
    .await
    .expect("rows");
    let row = rows.values().next().expect("cached");
    assert_eq!(row.body, "Fix the login screen bug");
    assert_eq!(row.input_class, InputClass::Internal);
    assert_eq!(t.step(&rid("r-3")).await.expect("step"), Step::Nothing);
    let req =
        w.t.json_rows("SELECT purpose, priority, state FROM forge.llm_requests")
            .await;
    assert_eq!(req[0]["purpose"], "translate");
    assert_eq!(req[0]["priority"], "idle");
    assert_eq!(req[0]["state"], "succeeded");
}

#[tokio::test]
async fn an_edited_source_starts_the_job_over() {
    let w = world(TITLE).await;
    let provider = Scripted::new(&[r#"{"text": "Fix the logout screen"}"#]);
    let mut t = translator(&w, provider, true);
    store::enqueue_merge_request(&w.t.db, w.mr, &[Lang::En], Origin::Backfill, None)
        .await
        .expect("enqueued");
    w.t.commit_audited(
        ("project", w.project.get()),
        &[format!(
            "UPDATE forge.merge_requests SET title = 'ログアウト画面を直します', revision = revision + 1 WHERE id = {}",
            w.mr.get()
        )],
    )
    .await;
    assert_eq!(t.step(&rid("r-1")).await.expect("step"), Step::Worked);
    let title = jobs(&w)
        .await
        .into_iter()
        .find(|j| j.field == "title")
        .expect("title");
    assert_eq!(
        title.source_sha256,
        translate::sha256_hex("ログアウト画面を直します"),
        "the job follows the source"
    );
}

#[tokio::test]
async fn a_model_that_is_not_loaded_holds_without_a_call() {
    let w = world(TITLE).await;
    let provider = Scripted::new(&[GOOD]);
    let mut t = translator(&w, provider.clone(), false);
    store::enqueue_merge_request(&w.t.db, w.mr, &[Lang::En], Origin::OnDemand, None)
        .await
        .expect("enqueued");
    let step = t.step(&rid("r-1")).await.expect("step");
    assert!(
        matches!(step, Step::Held(Hold::ModelNotLoaded, _)),
        "{step:?}"
    );
    assert_eq!(
        provider.calls.load(Ordering::SeqCst),
        0,
        "never loads the model"
    );
    assert_eq!(
        store::last_hold(&w.t.db).await.expect("hold").map(|h| h.0),
        Some("model_not_loaded".to_owned())
    );
}

#[tokio::test]
async fn a_refused_answer_retries_the_job_later() {
    let w = world(TITLE).await;
    let provider = Scripted::new(&[r#"{"text": "OK @root"}"#]);
    let mut t = translator(&w, provider, true);
    store::enqueue_merge_request(&w.t.db, w.mr, &[Lang::En], Origin::OnDemand, None)
        .await
        .expect("enqueued");
    assert_eq!(t.step(&rid("r-1")).await.expect("step"), Step::Worked);
    let title = jobs(&w)
        .await
        .into_iter()
        .find(|j| j.field == "title")
        .expect("title");
    assert_eq!(title.state, JobState::Pending);
    assert_eq!(title.attempts, 1);
    assert_eq!(title.last_error.as_deref(), Some("FG-LLM-0011"));
    assert_eq!(
        t.step(&rid("r-2")).await.expect("step"),
        Step::Nothing,
        "it waits"
    );
}

#[tokio::test]
async fn a_confidential_source_keeps_its_class() {
    let w = world(TITLE).await;
    let provider = Scripted::new(&[GOOD]);
    let mut t = translator(&w, provider, true);
    t.sources = Arc::new(Fixed(TITLE.to_owned(), InputClass::Confidential));
    store::enqueue_merge_request(&w.t.db, w.mr, &[Lang::En], Origin::OnDemand, None)
        .await
        .expect("enqueued");
    assert_eq!(t.step(&rid("r-1")).await.expect("step"), Step::Worked);
    let rows = store::chunk_rows(
        &w.t.db,
        &[translate::sha256_hex(TITLE)],
        Lang::En,
        translate::PROMPT_VERSION,
    )
    .await
    .expect("rows");
    assert_eq!(
        rows.values().next().expect("cached").input_class,
        InputClass::Confidential
    );
}
