//! The Ollama provider (plan 19 §2): `POST {endpoint}/api/chat` (one
//! answer, no streaming, `format: "json"`, `think: false`, the configured
//! `num_ctx`),
//! `GET {endpoint}/api/tags` (the model's digest) and, for `forge doctor`
//! only, `GET {endpoint}/api/ps` (the context a loaded model runs with).
//!
//! Transport: rustls with `llm.ca_file`'s roots only (no public roots), no
//! proxy, no redirect, `llm.timeout_ms` per call (connect at most 3 s), at
//! most [`MAX_BODY_BYTES`] read. The endpoint was checked to be loopback or
//! an allowed in-house host when the configuration was loaded.
//!
//! Every failure is `FG-LLM-0001` with `reason` (`connect`,
//! `connect_timeout`, `timeout`, `redirect`, `request`, `status_<code>`,
//! `body_too_large`, `body_invalid`); the provider's error text is never
//! passed on (it may quote the prompt).

use std::time::Duration;

use forge_core::llm::{ChatFuture, ChatReply, ChatRequest, LlmProvider, ModelRef, ReplyTiming};
use forge_errors::{ErrorCode, ForgeError};
use serde_json::{json, Value};

use crate::DigestFuture;

/// The largest answer read.
pub const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;

/// An HTTP client with the gateway's rules (module docs).
pub(crate) fn client(
    ca_pem: Option<&[u8]>,
    timeout: Duration,
) -> Result<reqwest::Client, ForgeError> {
    let invalid = |reason: &'static str| {
        ForgeError::new(ErrorCode::ConfigInvalid)
            .with_context("config_key", "llm.ca_file")
            .with_context("reason", reason)
    };
    let mut builder = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(timeout.min(Duration::from_secs(3)))
        .timeout(timeout)
        .tls_built_in_root_certs(false)
        .user_agent(concat!("gitstation/", env!("CARGO_PKG_VERSION")));
    if let Some(pem) = ca_pem {
        let certs = reqwest::Certificate::from_pem_bundle(pem)
            .map_err(|e| invalid("invalid_pem").with_source(e))?;
        if certs.is_empty() {
            return Err(invalid("no_certificate"));
        }
        for cert in certs {
            builder = builder.add_root_certificate(cert);
        }
    }
    builder.build().map_err(|e| {
        ForgeError::new(ErrorCode::Internal)
            .with_context("reason", "http_client")
            .with_source(e)
    })
}

/// A transport error as the reason it means (never its text).
pub(crate) fn classify(e: &reqwest::Error) -> &'static str {
    if e.is_connect() && e.is_timeout() {
        "connect_timeout"
    } else if e.is_timeout() {
        "timeout"
    } else if e.is_connect() {
        "connect"
    } else if e.is_redirect() {
        "redirect"
    } else {
        "request"
    }
}

pub(crate) fn unavailable(reason: impl std::fmt::Display) -> ForgeError {
    ForgeError::new(ErrorCode::LlmUnavailable).with_context("reason", reason)
}

/// Read at most `max` bytes of a 2xx body.
pub(crate) async fn read_body(
    sent: Result<reqwest::Response, reqwest::Error>,
    max: usize,
) -> Result<Vec<u8>, ForgeError> {
    let mut response = sent.map_err(|e| unavailable(classify(&e)))?;
    let status = response.status();
    if !status.is_success() {
        return Err(unavailable(format_args!("status_{}", status.as_u16())));
    }
    let mut body = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if body.len() + chunk.len() > max {
                    return Err(unavailable("body_too_large"));
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => return Ok(body),
            Err(e) => return Err(unavailable(classify(&e))),
        }
    }
}

/// How a model is loaded in Ollama now (`/api/ps`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Loaded {
    /// Not in memory: the next call loads it with the caller's `num_ctx`.
    NotLoaded,
    /// In memory with this context length (`context_length`).
    Context(u64),
    /// In memory, but this Ollama does not report its context length.
    Unknown,
}

/// The `models` list of an `/api/ps` body (`FG-LLM-0001
/// reason=body_invalid` without one).
fn ps_models(body: &[u8]) -> Result<Vec<Value>, ForgeError> {
    let value: Value = serde_json::from_slice(body).map_err(|_| unavailable("body_invalid"))?;
    match value.get("models") {
        Some(Value::Array(models)) => Ok(models.clone()),
        _ => Err(unavailable("body_invalid")),
    }
}

/// `model` among `/api/ps`'s loaded models: by its pinned digest first —
/// a shared Ollama may have loaded the same weights under another name
/// (Kanflow loads `qwen4:latest`, we pin the alias
/// `qwen4:35b-a3b-q4_K_M@sha256:…`; one digest, one model in memory) —
/// then by `name:tag`.
fn find_loaded<'a>(models: &'a [Value], model: &ModelRef) -> Option<&'a Value> {
    let named = |m: &&Value| {
        m.get("name").and_then(Value::as_str) == Some(model.name.as_str())
            || m.get("model").and_then(Value::as_str) == Some(model.name.as_str())
    };
    models
        .iter()
        .find(|m| {
            m.get("digest")
                .and_then(Value::as_str)
                .is_some_and(|d| model.digest_matches(d))
        })
        .or_else(|| models.iter().find(named))
}

/// Read `/api/ps`'s answer for `model` (matched by digest, then by
/// `name:tag`); an answer without a `models` list is `FG-LLM-0001
/// reason=body_invalid`.
pub fn parse_loaded(body: &[u8], model: &ModelRef) -> Result<Loaded, ForgeError> {
    let models = ps_models(body)?;
    let Some(entry) = find_loaded(&models, model) else {
        return Ok(Loaded::NotLoaded);
    };
    Ok(entry
        .get("context_length")
        .and_then(Value::as_u64)
        .map_or(Loaded::Unknown, Loaded::Context))
}

/// The Ollama HTTP API.
pub struct OllamaProvider {
    client: reqwest::Client,
    endpoint: String,
    /// `llm.keep_alive`: sent with every chat so a shared Ollama keeps the
    /// model loaded as long as its other users ask (`None`: not sent, the
    /// server's `OLLAMA_KEEP_ALIVE` applies).
    keep_alive: Option<String>,
}

impl std::fmt::Debug for OllamaProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OllamaProvider")
            .field("endpoint", &self.endpoint)
            .finish_non_exhaustive()
    }
}

impl OllamaProvider {
    /// `endpoint`: the checked origin (`llm.endpoint`).
    pub fn new(
        endpoint: &str,
        ca_pem: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<Self, ForgeError> {
        Ok(Self {
            client: client(ca_pem, timeout)?,
            endpoint: endpoint.trim_end_matches('/').to_owned(),
            keep_alive: None,
        })
    }

    /// Send `keep_alive` (`llm.keep_alive`) with every chat.
    #[must_use]
    pub fn with_keep_alive(mut self, keep_alive: Option<&str>) -> Self {
        self.keep_alive = keep_alive.map(str::to_owned);
        self
    }

    async fn chat_once(&self, request: &ChatRequest) -> Result<ChatReply, ForgeError> {
        let body = chat_body(request, self.keep_alive.as_deref());
        let sent = self
            .client
            .post(format!("{}/api/chat", self.endpoint))
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
            .await;
        let bytes = read_body(sent, MAX_BODY_BYTES).await?;
        parse_chat(&bytes)
    }

    async fn digest_once(&self, model: &str) -> Result<Option<String>, ForgeError> {
        let sent = self
            .client
            .get(format!("{}/api/tags", self.endpoint))
            .send()
            .await;
        let bytes = read_body(sent, MAX_BODY_BYTES).await?;
        let value: Value =
            serde_json::from_slice(&bytes).map_err(|_| unavailable("body_invalid"))?;
        let models = value
            .get("models")
            .and_then(Value::as_array)
            .ok_or_else(|| unavailable("body_invalid"))?;
        Ok(models
            .iter()
            .find(|m| {
                m.get("name").and_then(Value::as_str) == Some(model)
                    || m.get("model").and_then(Value::as_str) == Some(model)
            })
            .and_then(|m| m.get("digest"))
            .and_then(Value::as_str)
            .map(str::to_owned))
    }
}

/// An `/api/chat` answer: the answer is `message.content` only. A
/// thinking model's `message.thinking` is never read — it is not the
/// answer, and an answer that is only thinking (empty `content`) is
/// refused by the caller's output checks, never taken from the reasoning.
fn parse_chat(bytes: &[u8]) -> Result<ChatReply, ForgeError> {
    let value: Value = serde_json::from_slice(bytes).map_err(|_| unavailable("body_invalid"))?;
    let content = value
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(Value::as_str)
        .ok_or_else(|| unavailable("body_invalid"))?;
    let tokens = |key: &str| {
        value
            .get(key)
            .and_then(Value::as_u64)
            .map_or(0, |n| u32::try_from(n).unwrap_or(u32::MAX))
    };
    Ok(ChatReply {
        content: content.to_owned(),
        input_tokens: tokens("prompt_eval_count"),
        output_tokens: tokens("eval_count"),
        timing: parse_timing(&value),
    })
}

/// Ollama's durations of one chat (nanoseconds) as [`ReplyTiming`]
/// (`None` without `total_duration`).
pub fn parse_timing(value: &Value) -> Option<ReplyTiming> {
    let nanos = |key: &str| value.get(key).and_then(Value::as_u64);
    let total = nanos("total_duration")?;
    Some(ReplyTiming {
        total: Duration::from_nanos(total),
        eval: Duration::from_nanos(nanos("eval_duration").unwrap_or(0)),
        eval_count: nanos("eval_count").map_or(0, |n| u32::try_from(n).unwrap_or(u32::MAX)),
    })
}

/// One model as `/api/ps` lists it (plan 23: the idle gate starts only
/// when the configured model is loaded with the configured digest and
/// context, so a call never causes a reload).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resident {
    /// The digest Ollama reports (with or without `sha256:`).
    pub digest: Option<String>,
    pub context_length: Option<u64>,
}

/// `model` in an `/api/ps` body, matched by its pinned digest first, then
/// by `name:tag` (`None`: not loaded).
pub fn parse_resident(body: &[u8], model: &ModelRef) -> Result<Option<Resident>, ForgeError> {
    let models = ps_models(body)?;
    Ok(find_loaded(&models, model).map(|m| Resident {
        digest: m.get("digest").and_then(Value::as_str).map(str::to_owned),
        context_length: m.get("context_length").and_then(Value::as_u64),
    }))
}

/// The boxed future of [`ResidentProbe::resident`].
pub type ResidentFuture<'a> = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<Option<Resident>, ForgeError>> + Send + 'a>,
>;

/// Where the idle gate reads which model is loaded (`/api/ps`).
pub trait ResidentProbe: Send + Sync {
    fn resident<'a>(&'a self, model: &'a ModelRef) -> ResidentFuture<'a>;
}

impl ResidentProbe for OllamaProvider {
    fn resident<'a>(&'a self, model: &'a ModelRef) -> ResidentFuture<'a> {
        Box::pin(async move {
            let sent = self
                .client
                .get(format!("{}/api/ps", self.endpoint))
                .send()
                .await;
            let bytes = read_body(sent, MAX_BODY_BYTES).await?;
            parse_resident(&bytes, model)
        })
    }
}

impl OllamaProvider {
    /// How `model` is loaded now (`GET /api/ps`; `forge doctor`'s
    /// `llm.num_ctx`). Failures are `FG-LLM-0001` with `reason`.
    pub async fn loaded(&self, model: &ModelRef) -> Result<Loaded, ForgeError> {
        let sent = self
            .client
            .get(format!("{}/api/ps", self.endpoint))
            .send()
            .await;
        let bytes = read_body(sent, MAX_BODY_BYTES).await?;
        parse_loaded(&bytes, model)
    }
}

impl LlmProvider for OllamaProvider {
    fn chat<'a>(&'a self, request: &'a ChatRequest) -> ChatFuture<'a> {
        Box::pin(self.chat_once(request))
    }
}

impl crate::ModelCatalog for OllamaProvider {
    fn digest<'a>(&'a self, model: &'a str) -> DigestFuture<'a> {
        Box::pin(self.digest_once(model))
    }
}

/// The `/api/chat` body: one JSON answer, no streaming, no thinking, the
/// configured `num_ctx` and, when set, `keep_alive` (the same values every
/// user of a shared Ollama sends, so the model is never reloaded for us).
///
/// `think: false`: a thinking model (qwen4) would otherwise reason first —
/// spending `num_predict` on it, or leaking it into the answer — and the
/// JSON / translation checks would refuse the result.
fn chat_body(request: &ChatRequest, keep_alive: Option<&str>) -> Value {
    let mut body = json!({
        "model": request.model,
        "stream": false,
        "think": false,
        "format": "json",
        "options": {"num_ctx": request.num_ctx},
        "messages": [
            {"role": "system", "content": request.system},
            {"role": "user", "content": request.user},
        ],
    });
    if let (Some(k), Some(map)) = (keep_alive, body.as_object_mut()) {
        map.insert("keep_alive".to_owned(), Value::String(k.to_owned()));
    }
    if let (Some(n), Some(options)) = (
        request.num_predict,
        body.get_mut("options").and_then(Value::as_object_mut),
    ) {
        options.insert("num_predict".to_owned(), Value::from(n));
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    const D_QWEN3: &str = "1111111111111111111111111111111111111111111111111111111111111111";
    const D_QWEN4: &str = "2590105c1e3ff8b0af8a47323af2ad954b1d4d547ff93b56ec765f9967d397cd";

    fn pinned(name: &str, digest: &str) -> ModelRef {
        ModelRef::parse(&format!("{name}@sha256:{digest}")).expect("model ref")
    }

    #[test]
    fn a_loaded_model_reports_its_context_length() {
        let qwen3 = pinned("qwen3:27b", D_QWEN3);
        let ps = br#"{"models":[
            {"name":"other:7b","model":"other:7b","context_length":4096},
            {"name":"qwen3:27b","model":"qwen3:27b","context_length":8192}]}"#;
        assert_eq!(
            parse_loaded(ps, &qwen3).expect("parsed"),
            Loaded::Context(8192)
        );
        assert_eq!(
            parse_loaded(ps, &pinned("missing:1b", D_QWEN4)).expect("parsed"),
            Loaded::NotLoaded
        );
        assert_eq!(
            parse_loaded(br#"{"models":[{"model":"qwen3:27b"}]}"#, &qwen3).expect("parsed"),
            Loaded::Unknown
        );
        assert_eq!(
            parse_loaded(br#"{"models":[]}"#, &qwen3).expect("parsed"),
            Loaded::NotLoaded
        );
        for bad in [&b"<html>"[..], br#"{"error":"x"}"#] {
            let e = parse_loaded(bad, &qwen3).expect_err("invalid");
            assert_eq!(e.code(), ErrorCode::LlmUnavailable);
        }
    }

    fn request() -> ChatRequest {
        ChatRequest {
            model: "qwen3:27b".to_owned(),
            system: "s".to_owned(),
            user: "u".to_owned(),
            num_ctx: 12_288,
            num_predict: None,
        }
    }

    #[test]
    fn the_chat_body_carries_keep_alive_only_when_configured() {
        // A shared Ollama: the same num_ctx and keep_alive as its other
        // users, or our call resets the model's unload timer (reload).
        let body = chat_body(&request(), Some("168h"));
        assert_eq!(body["keep_alive"], "168h");
        assert_eq!(body["options"]["num_ctx"], 12_288);
        assert_eq!(body["stream"], false);
        assert_eq!(body["format"], "json");
        assert!(chat_body(&request(), None).get("keep_alive").is_none());
    }

    #[test]
    fn num_predict_is_sent_only_when_bounded() {
        assert!(chat_body(&request(), None)["options"]
            .get("num_predict")
            .is_none());
        let mut bounded = request();
        bounded.num_predict = Some(1600);
        assert_eq!(chat_body(&bounded, None)["options"]["num_predict"], 1600);
        assert_eq!(chat_body(&bounded, None)["options"]["num_ctx"], 12_288);
    }

    #[test]
    fn timings_and_the_resident_model_are_read() {
        let v: Value = serde_json::from_str(
            r#"{"total_duration": 3000000000, "eval_duration": 2000000000, "eval_count": 100}"#,
        )
        .expect("json");
        let t = parse_timing(&v).expect("timing");
        assert_eq!(t.total, Duration::from_secs(3));
        assert_eq!(t.tokens_per_second(), Some(50.0));
        assert!(parse_timing(&serde_json::json!({})).is_none());
        let ps = br#"{"models":[{"name":"qwen3:27b","model":"qwen3:27b","digest":"abc","context_length":8192}]}"#;
        let qwen3 = pinned("qwen3:27b", D_QWEN3);
        assert_eq!(
            parse_resident(ps, &qwen3).expect("parsed"),
            Some(Resident {
                digest: Some("abc".to_owned()),
                context_length: Some(8192)
            })
        );
        assert_eq!(
            parse_resident(ps, &pinned("other:1b", D_QWEN4)).expect("parsed"),
            None
        );
        assert!(parse_resident(b"<html>", &qwen3).is_err());
    }

    #[test]
    fn the_resident_model_is_found_by_digest_under_another_name() {
        // Kanflow loads `qwen4:latest`; we pin the alias with the same
        // digest. One model in memory: it is ours, not "not loaded".
        let ps = format!(
            r#"{{"models":[
            {{"name":"other:7b","model":"other:7b","digest":"{D_QWEN3}","context_length":4096}},
            {{"name":"qwen4:latest","model":"qwen4:latest","digest":"{D_QWEN4}","context_length":12288}}]}}"#
        );
        let ours = pinned("qwen4:35b-a3b-q4_K_M", D_QWEN4);
        assert_eq!(
            parse_resident(ps.as_bytes(), &ours).expect("parsed"),
            Some(Resident {
                digest: Some(D_QWEN4.to_owned()),
                context_length: Some(12_288)
            })
        );
        assert_eq!(
            parse_loaded(ps.as_bytes(), &ours).expect("parsed"),
            Loaded::Context(12_288)
        );
        // The digest wins over a same-named entry with other weights.
        let stale = format!(
            r#"{{"models":[
            {{"name":"qwen4:35b-a3b-q4_K_M","digest":"{D_QWEN3}","context_length":4096}},
            {{"name":"qwen4:latest","digest":"sha256:{D_QWEN4}","context_length":12288}}]}}"#
        );
        assert_eq!(
            parse_loaded(stale.as_bytes(), &ours).expect("parsed"),
            Loaded::Context(12_288)
        );
        // Other weights resident: not ours.
        let other = format!(
            r#"{{"models":[{{"name":"qwen3.8:27b","digest":"{D_QWEN3}","context_length":12288}}]}}"#
        );
        assert_eq!(
            parse_resident(other.as_bytes(), &ours).expect("parsed"),
            None
        );
    }

    #[test]
    fn the_chat_body_turns_thinking_off() {
        for keep_alive in [None, Some("168h")] {
            assert_eq!(chat_body(&request(), keep_alive)["think"], false);
        }
    }

    #[test]
    fn thinking_text_is_never_the_answer() {
        let reply = parse_chat(
            br#"{"message":{"role":"assistant","content":"{\"text\":\"ok\"}",
                "thinking":"Okay, the user wants JSON. Let me think..."},
                "prompt_eval_count":10,"eval_count":5}"#,
        )
        .expect("reply");
        assert_eq!(reply.content, r#"{"text":"ok"}"#);
        assert!(!reply.content.contains("think"));
        assert_eq!((reply.input_tokens, reply.output_tokens), (10, 5));
        // Only thinking, no answer: an empty answer, never the reasoning.
        let only = parse_chat(br#"{"message":{"content":"","thinking":"hmm"}}"#).expect("reply");
        assert_eq!(only.content, "");
        // No `content` at all is an invalid body, even with thinking.
        let e = parse_chat(br#"{"message":{"thinking":"hmm"}}"#).expect_err("invalid");
        assert_eq!(e.code(), ErrorCode::LlmUnavailable);
    }

    #[test]
    fn the_provider_keeps_the_configured_keep_alive() {
        let p = OllamaProvider::new("http://127.0.0.1:11434", None, Duration::from_secs(1))
            .expect("provider");
        assert_eq!(p.keep_alive, None);
        let p = p.with_keep_alive(Some("-1"));
        assert_eq!(p.keep_alive.as_deref(), Some("-1"));
    }
}
