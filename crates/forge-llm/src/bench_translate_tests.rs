use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use forge_core::llm::{ChatFuture, ChatReply, ReplyTiming};
use forge_errors::ErrorCode;

use super::*;
use crate::bench::load_sets;

fn committed_samples() -> Vec<Sample> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("evals");
    let cases = load_sets(&dir).expect("the eval sets parse");
    samples(&cases).expect("the translate samples are valid")
}

fn model() -> ModelRef {
    ModelRef::parse(&format!("qwen3:27b@sha256:{}", "a".repeat(64))).expect("model")
}

/// Answers every call with `answer(user message)`.
struct Scripted<F: Fn(&str) -> String + Send + Sync> {
    answer: F,
    calls: AtomicUsize,
}

impl<F: Fn(&str) -> String + Send + Sync> LlmProvider for Scripted<F> {
    fn chat<'a>(&'a self, request: &'a ChatRequest) -> ChatFuture<'a> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            assert_eq!(request.num_predict, Some(1600));
            Ok(ChatReply {
                content: (self.answer)(&request.user),
                input_tokens: 100,
                output_tokens: 50,
                timing: Some(ReplyTiming {
                    total: Duration::from_secs(2),
                    eval: Duration::from_secs(1),
                    eval_count: 40,
                }),
            })
        })
    }
}

fn source_of(user: &str) -> String {
    let start = user
        .find("<<<SOURCE\n")
        .map_or(0, |i| i + "<<<SOURCE\n".len());
    let end = user.rfind("\nSOURCE>>>").unwrap_or(user.len());
    user[start..end].to_owned()
}

#[test]
fn fifteen_samples_per_language_each_detected_as_labelled() {
    let samples = committed_samples();
    for lang in Lang::ALL {
        assert_eq!(
            samples.iter().filter(|s| s.source == lang).count(),
            15,
            "{lang}"
        );
    }
}

#[tokio::test]
async fn an_echo_is_never_counted_as_a_translation() {
    let samples = committed_samples();
    let echo = Scripted {
        answer: |user: &str| serde_json::json!({ "text": source_of(user) }).to_string(),
        calls: AtomicUsize::new(0),
    };
    let r = run(
        &echo,
        &model(),
        8192,
        1600,
        Duration::from_secs(60),
        &samples,
    )
    .await
    .expect("measured");
    assert_eq!(r.calls, 90, "every sample into the two other languages");
    assert_eq!(echo.calls.load(Ordering::SeqCst), 90);
    assert_eq!(r.passed, 0);
    assert_eq!(r.refused.get("not_translated"), Some(&90));
    assert_eq!(r.median_tokens_per_second, Some(40.0));
    assert!(r.pass_rate() < f64::EPSILON);
}

#[tokio::test]
async fn a_valid_translation_passes_and_a_provider_failure_stops_the_bench() {
    let one = vec![Sample {
        id: "translate/en-x".to_owned(),
        source: Lang::En,
        text: "Please check the deploy script with @suzuki before Friday.".to_owned(),
    }];
    let good = Scripted {
        answer: |user: &str| {
            let text = if user.contains("to Japanese") {
                "金曜までに ⟦P0⟧ さんとデプロイのスクリプトを確認してください。"
            } else {
                "Mohon periksa skrip deploy dengan ⟦P0⟧ sebelum hari Jumat."
            };
            serde_json::json!({ "text": text }).to_string()
        },
        calls: AtomicUsize::new(0),
    };
    let r = run(&good, &model(), 8192, 1600, Duration::from_secs(60), &one)
        .await
        .expect("measured");
    assert_eq!((r.calls, r.passed), (2, 2));
    assert!((r.pass_rate() - 1.0).abs() < f64::EPSILON);

    struct Down;
    impl LlmProvider for Down {
        fn chat<'a>(&'a self, _r: &'a ChatRequest) -> ChatFuture<'a> {
            Box::pin(async {
                Err(ForgeError::new(ErrorCode::LlmUnavailable).with_context("reason", "connect"))
            })
        }
    }
    let e = run(&Down, &model(), 8192, 1600, Duration::from_secs(60), &one)
        .await
        .expect_err("cannot measure");
    assert_eq!(e.code(), ErrorCode::LlmUnavailable);
}
