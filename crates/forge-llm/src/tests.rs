//! The gateway with a stand-in model and records (plan 19 L5-3). No real
//! Ollama: [`Fake`] answers from a script, and the HTTP provider is tested
//! against a local fake server.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use forge_core::llm::{
    prepare, ChatFuture, ChatReply, InputClass, InputLimits, InputPart, OutputPolicy,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Notify;

use super::*;

/// The model: answers from a script; optionally waits for a release.
#[derive(Default)]
struct Fake {
    answers: Mutex<Vec<Result<String, ErrorCode>>>,
    calls: AtomicUsize,
    gate: Option<Arc<Notify>>,
}

impl Fake {
    fn answering(answers: Vec<Result<String, ErrorCode>>) -> Self {
        Self {
            answers: Mutex::new(answers.into_iter().rev().collect()),
            ..Self::default()
        }
    }
}

impl LlmProvider for Fake {
    fn chat<'a>(&'a self, _request: &'a ChatRequest) -> ChatFuture<'a> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(gate) = &self.gate {
                gate.notified().await;
            }
            let next = self.answers.lock().expect("lock").pop();
            match next {
                Some(Ok(content)) => Ok(ChatReply {
                    content,
                    input_tokens: 50,
                    output_tokens: 5,
                    timing: None,
                }),
                Some(Err(code)) => Err(ForgeError::new(code).with_context("reason", "connect")),
                None => Err(ForgeError::new(ErrorCode::LlmUnavailable)
                    .with_context("reason", "script_empty")),
            }
        })
    }
}

/// The records, in memory.
#[derive(Default)]
struct Memory {
    requests: Mutex<Vec<(NewRequest, &'static str, Option<&'static str>)>>,
    advice: Mutex<Vec<NewAdvice>>,
}

impl Memory {
    fn states(&self) -> Vec<(&'static str, Option<&'static str>)> {
        self.requests
            .lock()
            .expect("lock")
            .iter()
            .map(|(_, s, c)| (*s, *c))
            .collect()
    }
}

impl Records for Memory {
    fn queued<'a>(&'a self, r: &'a NewRequest) -> RecordFuture<'a, i64> {
        Box::pin(async move {
            let mut rows = self.requests.lock().expect("lock");
            rows.push((r.clone(), "queued", None));
            Ok(i64::try_from(rows.len()).expect("small"))
        })
    }

    fn running(&self, id: i64) -> RecordFuture<'_, bool> {
        Box::pin(async move {
            let mut rows = self.requests.lock().expect("lock");
            let row = &mut rows[usize::try_from(id - 1).expect("id")];
            row.1 = "running";
            Ok(true)
        })
    }

    fn finished(&self, id: i64, ending: Ending, _usage: Usage) -> RecordFuture<'_, bool> {
        Box::pin(async move {
            let mut rows = self.requests.lock().expect("lock");
            let row = &mut rows[usize::try_from(id - 1).expect("id")];
            (row.1, row.2) = match ending {
                Ending::Succeeded => ("succeeded", None),
                Ending::Failed(c) => ("failed", Some(c.id())),
                Ending::Abandoned(c) => ("abandoned", Some(c.id())),
            };
            Ok(true)
        })
    }

    fn advice<'a>(&'a self, a: &'a NewAdvice) -> RecordFuture<'a, i64> {
        Box::pin(async move {
            let mut rows = self.advice.lock().expect("lock");
            rows.push(a.clone());
            Ok(i64::try_from(rows.len()).expect("small"))
        })
    }
}

struct Catalog(Mutex<Option<String>>);

impl ModelCatalog for Catalog {
    fn digest<'a>(&'a self, _model: &'a str) -> DigestFuture<'a> {
        Box::pin(async move { Ok(self.0.lock().expect("lock").clone()) })
    }
}

fn digest() -> String {
    "d".repeat(64)
}

fn config(paused: bool) -> GatewayConfig {
    GatewayConfig {
        model: ModelRef::parse(&format!("qwen3:27b@sha256:{}", digest())).expect("model"),
        num_ctx: 8192,
        concurrency: 1,
        paused,
        call_timeout: Duration::from_secs(600),
    }
}

fn submission(purpose: Purpose, class: InputClass) -> Submission {
    Submission {
        purpose,
        priority: None,
        subject_kind: forge_core::llm::SubjectKind::MergeRequest,
        subject_id: Some(7),
        project: None,
        requested_by: None,
        head_sha: Some("a".repeat(40)),
        deep_review: None,
        prompt: Prompt {
            id: "mr_review".to_owned(),
            version: 1,
            system: "Review the diff.".to_owned(),
        },
        input: prepare(
            vec![InputPart::new(
                "diff",
                class,
                "+    let attempts = 3;\n+    upload(&file).await.unwrap();",
            )
            .with_path("src/upload.rs")],
            &InputLimits::default(),
        )
        .expect("input"),
        policy: OutputPolicy::default(),
        request_id: RequestId::parse("req-llm-test").expect("id"),
    }
}

const GOOD: &str = r#"{"summary": "Adds retries.", "findings": [
  {"severity": "high", "path": "src/upload.rs", "line": 2, "quote": "upload(&file).await.unwrap();",
   "message": "unwrap on a network call", "confidence": 0.9},
  {"severity": "low", "path": "src/upload.rs", "line": 1, "quote": "nothing like this is there",
   "message": "invented", "confidence": 0.9}]}"#;

#[tokio::test]
async fn an_advice_is_written_and_its_class_kept() {
    let records = Arc::new(Memory::default());
    let gw = Gateway::new(
        config(false),
        Arc::new(Fake::answering(vec![Ok(GOOD.to_owned())])),
        records.clone(),
    );
    let out = gw
        .submit(submission(Purpose::MrReview, InputClass::Confidential))
        .await
        .expect("advised");
    let Outcome::Advised(advised) = out else {
        panic!("not advised: {out:?}");
    };
    assert_eq!(advised.advice.findings.len(), 1);
    assert_eq!(advised.advice.dropped_evidence, 1);
    assert_eq!(records.states(), vec![("succeeded", None)]);
    let rows = records.advice.lock().expect("lock");
    assert_eq!(rows[0].input_class, InputClass::Confidential);
    assert_eq!(rows[0].dropped_findings, 1);
    assert!(rows[0].degraded, "a finding was dropped for its evidence");
    assert_eq!(rows[0].findings[0]["severity"], "high");
    let requests = records.requests.lock().expect("lock");
    // Only the hash of the input is recorded.
    assert_eq!(requests[0].0.input_sha256.len(), 64);
    assert_eq!(
        requests[0].0.model_digest.as_deref(),
        Some(digest().as_str())
    );
    let m = gw.metrics();
    assert_eq!(
        m.counter(metrics::REQUESTS, "purpose=\"mr_review\",outcome=\"ok\""),
        1
    );
    assert_eq!(
        m.counter(metrics::EVIDENCE_DROPPED, "purpose=\"mr_review\""),
        1
    );
    assert_eq!(m.samples(metrics::QUEUE_WAIT, "priority=\"review\""), 1);
}

#[tokio::test]
async fn llm_unavailable_is_an_error_never_a_success() {
    let records = Arc::new(Memory::default());
    let gw = Gateway::new(
        config(false),
        Arc::new(Fake::answering(vec![Err(ErrorCode::LlmUnavailable)])),
        records.clone(),
    );
    let err = gw
        .submit(submission(Purpose::MrReview, InputClass::Internal))
        .await
        .expect_err("error");
    assert_eq!(err.code(), ErrorCode::LlmUnavailable);
    assert_eq!(records.states(), vec![("failed", Some("FG-LLM-0001"))]);
    assert!(records.advice.lock().expect("lock").is_empty());

    // Two invalid answers: FG-LLM-0002, counted.
    let gw = Gateway::new(
        config(false),
        Arc::new(Fake::answering(vec![
            Ok("x".to_owned()),
            Ok("y".to_owned()),
        ])),
        records.clone(),
    );
    let err = gw
        .submit(submission(Purpose::MrReview, InputClass::Internal))
        .await
        .expect_err("error");
    assert_eq!(err.code(), ErrorCode::LlmOutputInvalid);
    assert_eq!(
        gw.metrics()
            .counter(metrics::OUTPUT_INVALID, "purpose=\"mr_review\""),
        1
    );
}

#[tokio::test]
async fn paused_gateway_queues_nothing_new() {
    let records = Arc::new(Memory::default());
    let fake = Arc::new(Fake::answering(vec![Ok(GOOD.to_owned())]));
    let gw = Gateway::new(config(true), fake.clone(), records.clone());
    let out = gw
        .submit(submission(Purpose::MrReview, InputClass::Internal))
        .await
        .expect("paused");
    assert_eq!(out, Outcome::Paused);
    assert!(records.states().is_empty(), "no record");
    assert_eq!(fake.calls.load(Ordering::SeqCst), 0, "no model call");
    gw.resume();
    assert!(matches!(
        gw.submit(submission(Purpose::MrReview, InputClass::Internal))
            .await
            .expect("resumed"),
        Outcome::Advised(_)
    ));
    gw.pause();
    assert!(gw.is_paused());
}

#[test]
fn the_stored_pause_is_followed_and_the_config_pause_wins() {
    let records = Arc::new(Memory::default());
    let fake = Arc::new(Fake::answering(vec![]));
    let gw = Gateway::new(config(false), fake.clone(), records.clone());
    // An administrator's pause (forge.llm_gateway) pauses; its resume resumes.
    assert!(gw.follow_stored_pause(true));
    assert!(gw.is_paused());
    assert!(!gw.follow_stored_pause(true), "no change, nothing to log");
    assert!(gw.follow_stored_pause(false));
    assert!(!gw.is_paused());
    // `llm.paused = true` in the config: the stored resume never overrides it.
    let held = Gateway::new(config(true), fake, records);
    assert!(!held.follow_stored_pause(false));
    assert!(held.is_paused());
}

#[tokio::test]
async fn model_digest_mismatch_stops_gateway() {
    let records = Arc::new(Memory::default());
    let fake = Arc::new(Fake::answering(vec![Ok(GOOD.to_owned())]));
    let gw = Gateway::new(config(false), fake.clone(), records.clone());
    let catalog = Catalog(Mutex::new(Some(format!("sha256:{}", "e".repeat(64)))));
    let err = gw.verify_model(&catalog).await.expect_err("mismatch");
    assert_eq!(err.code(), ErrorCode::LlmModelDigestMismatch);
    assert!(err.to_string().contains("actual_digest="), "{err}");
    assert!(gw.is_stopped());
    let err = gw
        .submit(submission(Purpose::MrReview, InputClass::Internal))
        .await
        .expect_err("stopped");
    assert_eq!(err.code(), ErrorCode::LlmModelDigestMismatch);
    assert!(records.states().is_empty());
    assert_eq!(fake.calls.load(Ordering::SeqCst), 0);
    // A missing model is a mismatch too.
    *catalog.0.lock().expect("lock") = None;
    let err = gw.verify_model(&catalog).await.expect_err("missing");
    assert!(err.to_string().contains("model_missing"), "{err}");
    // The pinned digest again: inference resumes.
    *catalog.0.lock().expect("lock") = Some(digest());
    gw.verify_model(&catalog).await.expect("matches");
    assert!(!gw.is_stopped());
    assert!(matches!(
        gw.submit(submission(Purpose::MrReview, InputClass::Internal))
            .await
            .expect("runs"),
        Outcome::Advised(_)
    ));
}

#[tokio::test(start_paused = true)]
async fn a_request_waiting_past_its_deadline_is_abandoned() {
    let records = Arc::new(Memory::default());
    let gate = Arc::new(Notify::new());
    let fake = Arc::new(Fake {
        answers: Mutex::new(vec![Ok(GOOD.to_owned()), Ok(GOOD.to_owned())]),
        calls: AtomicUsize::new(0),
        gate: Some(gate.clone()),
    });
    let gw = Gateway::new(config(false), fake.clone(), records.clone());
    // A review holds the only slot (the model is slow) ...
    let first = tokio::spawn({
        let gw = gw.clone();
        async move {
            gw.submit(submission(Purpose::MrReview, InputClass::Internal))
                .await
        }
    });
    while fake.calls.load(Ordering::SeqCst) == 0 {
        tokio::task::yield_now().await;
    }
    // ... so an approval summary (interactive, 2 min) waits and gives up.
    let err = gw
        .submit(submission(Purpose::ApprovalSummary, InputClass::Internal))
        .await
        .expect_err("deadline");
    assert_eq!(err.code(), ErrorCode::LlmQueueDeadline);
    assert!(err.to_string().contains("priority=interactive"), "{err}");
    assert_eq!(gw.queue_len(), (0, 1));
    gate.notify_one();
    assert!(matches!(
        first.await.expect("join").expect("first"),
        Outcome::Advised(_)
    ));
    assert_eq!(
        records.states(),
        vec![("succeeded", None), ("abandoned", Some("FG-LLM-0004"))]
    );
    assert_eq!(gw.queue_len(), (0, 0), "the slot is free again");
}

#[tokio::test]
async fn kanflow_busy_holds_reviews_and_counts_the_yield_once() {
    let records = Arc::new(Memory::default());
    let gw = Gateway::new(
        config(false),
        Arc::new(Fake::answering(vec![Ok(GOOD.to_owned())])),
        records.clone(),
    );
    gw.set_conditions(Some(Kanflow::Busy), None);
    let waiting = tokio::spawn({
        let gw = gw.clone();
        async move {
            gw.submit(submission(Purpose::MrReview, InputClass::Internal))
                .await
        }
    });
    while gw.queue_len().0 == 0 {
        tokio::task::yield_now().await;
    }
    gw.tick();
    gw.tick();
    assert_eq!(gw.queue_len(), (1, 0), "held while a Kanflow user waits");
    assert_eq!(
        gw.metrics()
            .counter(metrics::YIELDS, "reason=\"kanflow_busy\""),
        1
    );
    gw.set_conditions(Some(Kanflow::Idle), None);
    assert!(matches!(
        waiting.await.expect("join").expect("ran"),
        Outcome::Advised(_)
    ));
}

/// One HTTP exchange per connection: the answer for each path.
async fn fake_ollama(
    routes: Vec<(&'static str, u16, String)>,
) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let n = sock.read(&mut chunk).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&buf).to_string();
                if let Some(head_end) = text.find("\r\n\r\n") {
                    let len = text[..head_end]
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                        })
                        .unwrap_or(0);
                    if buf.len() >= head_end + 4 + len {
                        break;
                    }
                }
            }
            let text = String::from_utf8_lossy(&buf).to_string();
            log.lock().expect("lock").push(text.clone());
            let path = text.split_whitespace().nth(1).unwrap_or("").to_owned();
            let (status, body) = routes
                .iter()
                .find(|(p, _, _)| *p == path)
                .map_or((404, String::new()), |(_, s, b)| (*s, b.clone()));
            let response = format!(
                "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(response.as_bytes()).await;
            let _ = sock.shutdown().await;
        }
    });
    (format!("http://{addr}"), seen)
}

#[tokio::test]
async fn the_ollama_provider_speaks_the_chat_and_tags_api() {
    let chat = serde_json::json!({
        "message": {"role": "assistant", "content": "{\"summary\": \"ok\"}"},
        "prompt_eval_count": 321, "eval_count": 12,
    })
    .to_string();
    let tags = serde_json::json!({"models": [
        {"name": "qwen3:27b", "model": "qwen3:27b", "digest": digest()},
    ]})
    .to_string();
    let ps = serde_json::json!({"models": [
        {"name": "qwen3:27b", "model": "qwen3:27b", "context_length": 4096},
    ]})
    .to_string();
    let (url, seen) = fake_ollama(vec![
        ("/api/chat", 200, chat),
        ("/api/tags", 200, tags),
        ("/api/ps", 200, ps),
    ])
    .await;
    let provider = ollama::OllamaProvider::new(&url, None, Duration::from_secs(5)).expect("client");
    let request = ChatRequest {
        model: "qwen3:27b".to_owned(),
        system: "sys".to_owned(),
        user: "data".to_owned(),
        num_ctx: 8192,
        num_predict: None,
    };
    let reply = provider.chat(&request).await.expect("reply");
    assert_eq!(reply.content, "{\"summary\": \"ok\"}");
    assert_eq!((reply.input_tokens, reply.output_tokens), (321, 12));
    let sent = seen.lock().expect("lock")[0].clone();
    assert!(sent.starts_with("POST /api/chat"), "{sent}");
    assert!(sent.contains("\"format\":\"json\""), "{sent}");
    assert!(sent.contains("\"num_ctx\":8192"), "{sent}");
    assert!(sent.contains("\"stream\":false"), "{sent}");
    // A thinking model (qwen4) is asked to answer without reasoning first.
    assert!(sent.contains("\"think\":false"), "{sent}");
    let found = ModelCatalog::digest(&provider, "qwen3:27b")
        .await
        .expect("tags");
    assert_eq!(found, Some(digest()));
    assert_eq!(
        ModelCatalog::digest(&provider, "other:1b")
            .await
            .expect("tags"),
        None
    );
    // forge doctor's llm.num_ctx reads the loaded model's context.
    assert_eq!(
        provider
            .loaded(&ModelRef::parse(&format!("qwen3:27b@sha256:{}", digest())).expect("model"))
            .await
            .expect("ps"),
        ollama::Loaded::Context(4096)
    );
}

#[tokio::test]
async fn ollama_failures_are_unavailable_with_a_reason() {
    let (url, _) = fake_ollama(vec![(
        "/api/chat",
        500,
        "{\"error\": \"model requires more system memory\"}".to_owned(),
    )])
    .await;
    let provider = ollama::OllamaProvider::new(&url, None, Duration::from_secs(5)).expect("client");
    let request = ChatRequest {
        model: "qwen3:27b".to_owned(),
        system: "s".to_owned(),
        user: "u".to_owned(),
        num_ctx: 8192,
        num_predict: None,
    };
    let err = provider.chat(&request).await.expect_err("500");
    assert_eq!(err.code(), ErrorCode::LlmUnavailable);
    assert!(err.to_string().contains("reason=status_500"), "{err}");
    assert!(
        !err.to_string().contains("memory"),
        "the provider's text stays out"
    );

    // Nothing listens: connect.
    let closed = {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        l.local_addr().expect("addr")
    };
    let provider =
        ollama::OllamaProvider::new(&format!("http://{closed}"), None, Duration::from_secs(2))
            .expect("client");
    let err = provider.chat(&request).await.expect_err("down");
    assert_eq!(err.code(), ErrorCode::LlmUnavailable);
}

#[test]
fn the_rules_deep_review_reason_comes_before_the_models() {
    use forge_core::llm::DeepReview;
    let model = DeepReview {
        reason: "touches the session cookie".to_owned(),
    };
    assert_eq!(crate::deep_review(None, None), None);
    assert_eq!(
        crate::deep_review(Some("migration"), None).as_deref(),
        Some("migration")
    );
    assert_eq!(
        crate::deep_review(None, Some(&model)).as_deref(),
        Some("touches the session cookie")
    );
    assert_eq!(
        crate::deep_review(Some("migration"), Some(&model)).as_deref(),
        Some("migration / AI: touches the session cookie")
    );
    let blank = DeepReview {
        reason: "  ".to_owned(),
    };
    assert_eq!(crate::deep_review(Some(" "), Some(&blank)), None);
}

/// Plan 22 stage 1: the merge risk layer asks through the same queue and
/// records, with its own check — an invalid answer twice is `FG-LLM-0002`
/// (never a value), a valid one writes no advice row, paused queues nothing.
#[tokio::test]
async fn submit_with_checks_the_answer_with_the_callers_check() {
    use forge_core::llm::merge_risk::{check_answer, AiLevel};
    let risk = |answers: Vec<Result<String, ErrorCode>>, paused: bool| {
        let records = Arc::new(Memory::default());
        let gw = Gateway::new(
            config(paused),
            Arc::new(Fake::answering(answers)),
            records.clone(),
        );
        let mut s = submission(Purpose::MergeRisk, InputClass::Internal);
        s.prompt = prompts::merge_risk();
        (gw, records, s)
    };
    let ok = r#"{"level": "warn", "class": "data_loss",
        "evidence": [{"path": "src/upload.rs", "quote": "upload(&file).await.unwrap();"}]}"#;
    let (gw, records, s) = risk(vec![Ok("not json".to_owned()), Ok(ok.to_owned())], false);
    let done = gw
        .submit_with(s, check_answer)
        .await
        .expect("checked")
        .expect("not paused");
    assert_eq!(done.attempts, 2);
    // The kept attempt's prompt tokens, not the sum of both.
    assert_eq!(done.input_tokens, 50);
    assert_eq!(done.value.level, AiLevel::Warn);
    assert_eq!(done.value.evidence.len(), 1);
    assert_eq!(records.states(), vec![("succeeded", None)]);
    assert!(
        records.advice.lock().expect("lock").is_empty(),
        "no advice row"
    );
    assert_eq!(
        records.requests.lock().expect("lock")[0].0.priority,
        Priority::Autofix
    );
    assert_eq!(
        gw.metrics()
            .counter(metrics::REQUESTS, "purpose=\"merge_risk\",outcome=\"ok\""),
        1
    );

    let (gw, records, s) = risk(vec![Ok("x".to_owned()), Ok("{}".to_owned())], false);
    let e = gw.submit_with(s, check_answer).await.expect_err("invalid");
    assert_eq!(e.code(), ErrorCode::LlmOutputInvalid);
    assert_eq!(records.states(), vec![("failed", Some("FG-LLM-0002"))]);

    let (gw, records, s) = risk(vec![Ok(ok.to_owned())], true);
    assert!(gw
        .submit_with(s, check_answer)
        .await
        .expect("paused")
        .is_none());
    assert!(records.states().is_empty());
}

fn translation(text: &str) -> (Submission, forge_core::llm::translate::Protected) {
    use forge_core::llm::translate::{protect, user_message, Lang};
    let p = protect(text);
    let mut s = submission(Purpose::Translate, InputClass::Internal);
    s.prompt = prompts::translate();
    s.input = prepare(
        vec![InputPart::new(
            "source",
            InputClass::Internal,
            user_message(&p, Lang::En, Lang::Ja),
        )],
        &InputLimits::default(),
    )
    .expect("input");
    (s, p)
}

const LIMITS: IdleLimits = IdleLimits {
    num_predict: 1600,
    timeout: Duration::from_secs(60),
};

#[tokio::test]
async fn an_idle_call_is_recorded_in_the_idle_tier_and_checked_once() {
    use forge_core::llm::translate::{check_answer, Lang};
    let (s, p) = translation("Please review the deploy script before Friday, it changed.");
    let good = r#"{"text": "金曜までにデプロイのスクリプトを確認してください。変わりました。"}"#;
    let records = Arc::new(Memory::default());
    let gw = Gateway::new(
        config(false),
        Arc::new(Fake::answering(vec![Ok(good.to_owned())])),
        records.clone(),
    );
    let call = gw
        .submit_idle(s, LIMITS, |raw| check_answer(raw, &p, Lang::En, Lang::Ja))
        .await
        .expect("admitted")
        .expect("not paused");
    assert!(call.result.expect("valid").contains("デプロイ"));
    assert!(!call.timed_out);
    assert_eq!(records.states(), vec![("succeeded", None)]);
    assert_eq!(
        records.requests.lock().expect("lock")[0].0.priority,
        Priority::Idle
    );
    assert_eq!(gw.queue_len(), (0, 0));
    assert_eq!(
        gw.idle_snapshot().last_other_end,
        None,
        "an idle call does not start the quiet period"
    );

    // A refused answer: no retry within the call, FG-LLM-0011 recorded.
    let (s, p) = translation("Please review the deploy script before Friday, it changed.");
    let fake = Arc::new(Fake::answering(vec![Ok(r#"{"text": "OK"}"#.to_owned())]));
    let records = Arc::new(Memory::default());
    let gw = Gateway::new(config(false), fake.clone(), records.clone());
    let call = gw
        .submit_idle(s, LIMITS, |raw| check_answer(raw, &p, Lang::En, Lang::Ja))
        .await
        .expect("admitted")
        .expect("not paused");
    assert_eq!(
        call.result.expect_err("refused").code(),
        ErrorCode::TranslationOutputInvalid
    );
    assert_eq!(fake.calls.load(Ordering::SeqCst), 1, "one call only");
    assert_eq!(records.states(), vec![("failed", Some("FG-LLM-0011"))]);
}

#[tokio::test(start_paused = true)]
async fn an_idle_call_times_out_and_says_so() {
    let (s, _) = translation("Please review the deploy script before Friday, it changed.");
    let fake = Arc::new(Fake {
        gate: Some(Arc::new(Notify::new())),
        ..Fake::default()
    });
    let records = Arc::new(Memory::default());
    let gw = Gateway::new(config(false), fake, records.clone());
    let call = gw
        .submit_idle(s, LIMITS, |raw| Ok(raw.to_owned()))
        .await
        .expect("admitted")
        .expect("not paused");
    assert!(call.timed_out);
    assert_eq!(
        call.result.expect_err("timeout").code(),
        ErrorCode::LlmUnavailable
    );
    assert_eq!(records.states(), vec![("failed", Some("FG-LLM-0001"))]);
    assert_eq!(gw.queue_len(), (0, 0), "the slot is free again");
}

#[tokio::test]
async fn an_idle_request_waits_behind_any_other_tier() {
    let (s, _) = translation("Please review the deploy script before Friday, it changed.");
    let gate = Arc::new(Notify::new());
    let fake = Arc::new(Fake {
        answers: Mutex::new(vec![Ok("x".to_owned()), Ok(GOOD.to_owned())]),
        gate: Some(gate.clone()),
        ..Fake::default()
    });
    let records = Arc::new(Memory::default());
    let mut cfg = config(false);
    cfg.concurrency = 2;
    let gw = Gateway::new(cfg, fake, records);
    let review = tokio::spawn({
        let gw = gw.clone();
        async move {
            gw.submit(submission(Purpose::MrReview, InputClass::Internal))
                .await
        }
    });
    while gw.queue_len().1 == 0 {
        tokio::task::yield_now().await;
    }
    let idle = tokio::spawn({
        let gw = gw.clone();
        async move { gw.submit_idle(s, LIMITS, |raw| Ok(raw.to_owned())).await }
    });
    while gw.queue_len().0 == 0 {
        tokio::task::yield_now().await;
    }
    assert_eq!(gw.queue_len(), (1, 1), "a free slot, but the review runs");
    gate.notify_one();
    assert!(matches!(
        review.await.expect("join").expect("ran"),
        Outcome::Advised(_)
    ));
    assert!(gw.idle_snapshot().last_other_end.is_some());
    while gw.queue_len().1 == 0 {
        tokio::task::yield_now().await;
    }
    gate.notify_one();
    let call = idle.await.expect("join").expect("ran").expect("not paused");
    assert_eq!(call.result.expect("raw"), "x");
}

#[tokio::test]
async fn an_idle_call_is_dropped_when_other_work_arrives() {
    let (s, _) = translation("Please review the deploy script before Friday, it changed.");
    let gate = Arc::new(Notify::new());
    let fake = Arc::new(Fake {
        answers: Mutex::new(vec![Ok(GOOD.to_owned())]),
        gate: Some(gate.clone()),
        ..Fake::default()
    });
    let records = Arc::new(Memory::default());
    let gw = Gateway::new(config(false), fake.clone(), records.clone());
    let idle = tokio::spawn({
        let gw = gw.clone();
        async move { gw.submit_idle(s, LIMITS, |raw| Ok(raw.to_owned())).await }
    });
    // The idle call is in the provider (waiting on the gate).
    while fake.calls.load(Ordering::SeqCst) == 0 {
        tokio::task::yield_now().await;
    }
    let review = tokio::spawn({
        let gw = gw.clone();
        async move {
            gw.submit(submission(Purpose::MrReview, InputClass::Internal))
                .await
        }
    });
    let call = idle.await.expect("join").expect("ran").expect("not paused");
    assert!(call.preempted, "the review does not wait for the idle call");
    assert!(call.result.is_err());
    // The review got the slot and runs now.
    while fake.calls.load(Ordering::SeqCst) < 2 {
        tokio::task::yield_now().await;
    }
    gate.notify_one();
    assert!(matches!(
        review.await.expect("join").expect("ran"),
        Outcome::Advised(_)
    ));
    let states = records.states();
    assert!(
        states.contains(&("abandoned", Some("FG-LLM-0001"))),
        "{states:?}"
    );
}
