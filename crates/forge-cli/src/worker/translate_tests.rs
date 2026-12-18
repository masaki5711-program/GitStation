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
                Some(800),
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
    fn resident<'a>(&'a self, _model: &'a ModelRef) -> ResidentFuture<'a> {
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
            review: None,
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
    // A title cannot be split smaller: never the identical prompt again.
    due_now(&w).await;
    assert_eq!(t.step(&rid("r-3")).await.expect("step"), Step::Worked);
    let title = jobs(&w)
        .await
        .into_iter()
        .find(|j| j.field == "title")
        .expect("title");
    assert_eq!(title.state, JobState::Failed);
    assert_eq!(title.last_error.as_deref(), Some("FG-LLM-0011"));
}

/// Make every pending job due now (the test does not wait its backoff).
async fn due_now(w: &World) {
    w.t.exec_superuser("UPDATE forge.translation_jobs SET next_attempt_at = now()")
        .await;
}

const LONG: &str = "ワーカーは毎秒キューを読み、空きができると次の仕事を始めます。そのあと結果とかかった時間を仕事の表に記録し、運用者が後から確かめられるようにします。記録は九十日のあいだ残り、そのあとは自動で消えます。\n\nデプロイの段階はリリースを各サーバーに順に写します。写すたびにヘルスチェックを確かめ、時間内に通らなければそのサーバーを前の版に戻します。戻したことは運用者に知らせ、次のサーバーには進みません。";

#[tokio::test]
async fn a_refused_chunk_is_asked_again_split_smaller() {
    let w = world(TITLE).await;
    let provider = Scripted::new(&[
        r#"{"text": "OK"}"#,
        r#"{"text": "The worker reads the queue every second and starts the next job when a slot is free. It then records the result and the time it took in the job table so that operators can check it later. The record is kept for ninety days and is then deleted automatically."}"#,
        r#"{"text": "The deploy step copies the release to every server in turn. After each copy it checks the health endpoint and rolls the server back to the previous version when the check does not pass in time. It tells the operators about the rollback and does not go on to the next server."}"#,
    ]);
    let mut t = translator(&w, provider.clone(), true);
    t.sources = Arc::new(Fixed(LONG.to_owned(), InputClass::Internal));
    // One chunk of the whole text; halved, one piece per paragraph.
    t.settings.cfg.chunk_chars = 300;
    store::enqueue_merge_request(&w.t.db, w.mr, &[Lang::En], Origin::OnDemand, None)
        .await
        .expect("enqueued");
    for i in 0..6 {
        due_now(&w).await;
        let step = t.step(&rid(&format!("r-{i}"))).await.expect("step");
        assert_ne!(step, Step::Nothing, "step {i}");
        let done = store::jobs_of(&w.t.db, JobKind::MergeRequest, w.mr.get(), Lang::En)
            .await
            .expect("jobs")
            .into_iter()
            .any(|j| j.field == "title" && j.state == JobState::Done);
        if done {
            break;
        }
    }
    assert_eq!(
        provider.calls.load(Ordering::SeqCst),
        3,
        "the whole, then two halves"
    );
    let rows = store::chunk_rows(
        &w.t.db,
        &[translate::sha256_hex(LONG)],
        Lang::En,
        translate::PROMPT_VERSION,
    )
    .await
    .expect("rows");
    let body = &rows.values().next().expect("the chunk, put together").body;
    assert!(
        body.contains("worker") && body.contains("deploy step"),
        "{body}"
    );
}

#[tokio::test]
async fn an_unreadable_budget_holds_without_a_call() {
    let w = world(TITLE).await;
    let provider = Scripted::new(&[GOOD]);
    let mut t = translator(&w, provider.clone(), true);
    t.settings.time_zone = "Nowhere/Invalid_Zone".to_owned();
    store::enqueue_merge_request(&w.t.db, w.mr, &[Lang::En], Origin::OnDemand, None)
        .await
        .expect("enqueued");
    let e = t.step(&rid("r-1")).await.expect_err("held");
    assert!(e.code().id().starts_with("FG-DB-"), "{e}");
    assert!(e
        .context()
        .iter()
        .any(|(k, v)| *k == "step" && v == "budget_read"));
    assert_eq!(
        provider.calls.load(Ordering::SeqCst),
        0,
        "never a call on an unknown budget"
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

/// The AI first pass's loader, answering that the change's marks could not
/// be read (fail closed: every path confidential).
struct MarksUnreadable;

impl ReviewSource for MarksUnreadable {
    fn load<'a>(
        &'a self,
        _: &'a ReviewCandidate,
        _: &'a RequestId,
    ) -> super::super::ai_review::LoadFuture<'a> {
        Box::pin(async {
            Ok(Load::Ready(Box::new(super::super::ai_review::Loaded {
                title: String::new(),
                description: String::new(),
                diff: forge_git::browse::Diff {
                    files: Vec::new(),
                    truncated: false,
                },
                marks: Marks::All,
            })))
        })
    }
}

/// The route never looks a branch up.
struct NoBranches;

impl forge_review::BranchProbe for NoBranches {
    fn branch_head<'a>(
        &'a self,
        _: forge_core::RepoId,
        _: &'a forge_core::RefName,
        _: &'a str,
    ) -> forge_core::namespace_resolver::LookupFuture<'a, forge_core::ObjectId> {
        Box::pin(async {
            Err(ForgeError::new(ErrorCode::Internal).with_context("reason", "no_branch_lookup"))
        })
    }
}

async fn get_translations(w: &World, who: forge_auth::Principal) -> serde_json::Value {
    use http_body_util::BodyExt;
    use tower::ServiceExt;
    let state = forge_web::AppState::new(
        "test",
        Vec::new(),
        Arc::new(w.t.db.clone()),
        forge_web::Lookups {
            namespaces: Arc::new(w.t.db.clone()),
            projects: Arc::new(w.t.db.clone()),
        },
    )
    .with_review(
        forge_review::Review::new(w.t.db.clone(), Arc::new(NoBranches)).with_translation(
            forge_review::translations::TranslateSettings {
                enabled: true,
                chunk_chars: 600,
                languages: vec![Lang::En],
            },
        ),
    );
    let mut req = axum::http::Request::builder()
        .method("GET")
        .uri(format!(
            "/api/v1/projects/{}/merge-requests/1/translations?lang=en",
            w.project.get()
        ))
        .body(axum::body::Body::empty())
        .expect("request");
    req.extensions_mut().insert(who);
    let res = forge_web::app(state, forge_web::AppConfig::default())
        .expect("router")
        .oneshot(req)
        .await
        .expect("infallible");
    assert_eq!(res.status(), axum::http::StatusCode::OK);
    let raw = res.into_body().collect().await.expect("body").to_bytes();
    serde_json::from_slice(&raw).expect("json")
}

#[tokio::test]
async fn a_confidential_merge_request_is_translated_and_withheld_from_agents() {
    let w = world(TITLE).await;
    let owner = forge_core::UserId::new(
        w.t.json_rows("SELECT id FROM forge.users WHERE username = 'alice'")
            .await[0]["id"]
            .as_i64()
            .expect("alice"),
    );
    let provider = Scripted::new(&[GOOD]);
    let mut t = translator(&w, provider, true);
    t.sources = Arc::new(DbSources {
        db: w.t.db.clone(),
        review: Some(Arc::new(MarksUnreadable)),
    });
    store::enqueue_merge_request(&w.t.db, w.mr, &[Lang::En], Origin::OnDemand, None)
        .await
        .expect("enqueued");
    for i in 0..2 {
        assert_eq!(
            t.step(&rid(&format!("r-{i}"))).await.expect("step"),
            Step::Worked
        );
    }
    let title = jobs(&w)
        .await
        .into_iter()
        .find(|j| j.field == "title")
        .expect("title");
    assert_eq!(title.state, JobState::Done);
    assert_eq!(title.input_class, InputClass::Confidential);
    let person = forge_auth::Principal::authenticated(
        owner,
        false,
        true,
        forge_auth::Credential::Session,
        forge_auth::AccountKind::Human,
    );
    let field = |body: &serde_json::Value| {
        body["fields"]
            .as_array()
            .expect("fields")
            .iter()
            .find(|f| f["field"] == "title")
            .cloned()
            .expect("title")
    };
    let seen = get_translations(&w, person).await;
    assert_eq!(field(&seen)["state"], "ready", "{seen}");
    assert_eq!(field(&seen)["body"], "Fix the login screen bug");
    let agent = forge_auth::Principal::authenticated(
        owner,
        false,
        true,
        forge_auth::Credential::Token(vec![forge_auth::Scope::ReadApi]),
        forge_auth::AccountKind::Human,
    )
    .as_agent(true);
    let hidden = get_translations(&w, agent).await;
    assert_eq!(field(&hidden)["state"], "withheld", "{hidden}");
    assert!(!hidden.to_string().contains("login screen"), "{hidden}");
}

/// Plan 23 phase 2: a document of the project is found by the backfill,
/// its section read from the knowledge search's row and translated (the
/// chunk shared with the merge request's title); a document too large to
/// translate is `skipped`, never silently pending.
#[tokio::test]
async fn a_document_is_backfilled_and_translated_and_a_too_large_one_skipped() {
    let w = world(TITLE).await;
    let p = w.project.get();
    w.t.exec_superuser(&format!(
        "INSERT INTO forge.search_entries (source_kind, project_id, source_key, title, \
           body_text, tokens, classification, source_updated_at) VALUES \
         ('document', {p}, 'specs/SPEC-0009.md', 't', '\n{TITLE}\n', ''::tsvector, 'internal', now()), \
         ('document', {p}, 'BIG-0001.md', 't', repeat('ログイン画面の不具合を直します。', 5000), \
          ''::tsvector, 'internal', now())"
    ))
    .await;
    let provider = Scripted::new(&[GOOD]);
    let mut t = translator(&w, provider.clone(), true);
    assert_eq!(
        t.backfill().await.expect("backfill"),
        3,
        "the MR and two documents"
    );
    for i in 0..6 {
        if t.step(&rid(&format!("r-d{i}"))).await.expect("step") == Step::Nothing {
            break;
        }
    }
    assert_eq!(
        provider.calls.load(Ordering::SeqCst),
        1,
        "one chunk, shared"
    );
    let docs = store::jobs_of(&w.t.db, JobKind::Document, p, Lang::En)
        .await
        .expect("jobs");
    let spec = docs
        .iter()
        .find(|j| j.field == "doc:SPEC-0009#0")
        .expect("the section's job");
    assert_eq!(spec.state, JobState::Done);
    let big = docs
        .iter()
        .find(|j| j.field == "doc:BIG-0001#0")
        .expect("the large document's job");
    assert_eq!(big.state, JobState::Skipped);
    // Seen: the next backfill does not look at them again.
    assert_eq!(t.backfill().await.expect("backfill"), 0);
    w.t.drop_now().await;
}
