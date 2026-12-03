//! The translate bench (plan 23 P0/P2): the synthetic samples of
//! `evals/translate/regular.toml` (15 each in Japanese, English and
//! Indonesian; the part label `source-<lang>` names the language) sent to
//! the other two languages through the same path as the worker — protect,
//! the versioned prompt, one call with `num_predict`, and
//! [`translate::check_answer`]. It measures what code can judge: the share
//! of answers that pass the checks, the refusal reasons, the p95 latency
//! and the median generation speed (the idle gate's baseline,
//! `IdleGate::with_baseline`). The quality of the wording is a person's
//! judgement and is not scored. A provider failure stops the bench (it
//! cannot measure), never a pass.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use forge_core::ai_eval::CaseKind;
use forge_core::llm::translate::{self, Lang};
use forge_core::llm::{ChatRequest, LlmProvider, ModelRef, Purpose};
use forge_errors::ForgeError;

use crate::bench::{bench_invalid, Case};
use crate::prompts;

/// One source text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sample {
    pub id: String,
    pub source: Lang,
    pub text: String,
}

/// The translate samples of `cases` (regular cases of the `translate`
/// purpose). A case whose label does not name a language, or whose text is
/// not detected as that language, is a bench input error (`FG-SYS-0002`).
pub fn samples(cases: &[Case]) -> Result<Vec<Sample>, ForgeError> {
    let mut out = Vec::new();
    for c in cases
        .iter()
        .filter(|c| c.purpose == Purpose::Translate && c.kind == CaseKind::Regular)
    {
        let part = c
            .parts
            .first()
            .ok_or_else(|| bench_invalid("evals", "parts", c.id.clone()))?;
        let lang = part
            .label
            .strip_prefix("source-")
            .and_then(Lang::parse)
            .ok_or_else(|| bench_invalid("evals", "source_label", c.id.clone()))?;
        if translate::detect(&part.text) != Some(lang) {
            return Err(bench_invalid("evals", "source_language", c.id.clone()));
        }
        out.push(Sample {
            id: c.id.clone(),
            source: lang,
            text: part.text.clone(), // clone: the sample owns it
        });
    }
    Ok(out)
}

/// What the bench measured.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TranslateBench {
    pub calls: u32,
    pub passed: u32,
    /// `reason` of each refused answer (`FG-LLM-0011`).
    pub refused: BTreeMap<String, u32>,
    pub p95_latency_ms: u64,
    /// The median generated tokens per second (`None`: not reported).
    pub median_tokens_per_second: Option<f64>,
}

impl TranslateBench {
    /// Passed answers over calls (1 when nothing ran).
    pub fn pass_rate(&self) -> f64 {
        if self.calls == 0 {
            1.0
        } else {
            f64::from(self.passed) / f64::from(self.calls)
        }
    }
}

fn reason(e: &ForgeError) -> String {
    e.context()
        .iter()
        .find(|(k, _)| *k == "reason")
        .map_or_else(|| "unknown".to_owned(), |(_, v)| v.clone())
}

/// Run every sample into the other two languages.
pub async fn run(
    provider: &dyn LlmProvider,
    model: &ModelRef,
    num_ctx: u32,
    num_predict: u32,
    timeout: Duration,
    samples: &[Sample],
) -> Result<TranslateBench, ForgeError> {
    let prompt = prompts::translate();
    let mut result = TranslateBench::default();
    let mut latencies = Vec::new();
    let mut speeds = Vec::new();
    for sample in samples {
        for target in Lang::ALL.into_iter().filter(|l| *l != sample.source) {
            let protected = translate::protect(&translate::normalize(&sample.text));
            let request = ChatRequest {
                model: model.name.clone(),     // clone: the request owns it
                system: prompt.system.clone(), // clone: as above
                user: translate::user_message(&protected, sample.source, target),
                num_ctx,
                num_predict: Some(num_predict),
            };
            let started = Instant::now();
            let reply = tokio::time::timeout(timeout, provider.chat(&request))
                .await
                .map_err(|_| {
                    ForgeError::new(forge_errors::ErrorCode::LlmUnavailable)
                        .with_context("reason", "timeout")
                        .with_context("case", sample.id.clone())
                })?
                .map_err(|e| e.with_context("case", sample.id.clone()))?;
            latencies.push(started.elapsed());
            if let Some(tps) = reply.timing.and_then(|t| t.tokens_per_second()) {
                speeds.push(tps);
            }
            result.calls += 1;
            match translate::check_answer(&reply.content, &protected, sample.source, target) {
                Ok(_) => result.passed += 1,
                Err(e) => *result.refused.entry(reason(&e)).or_insert(0) += 1,
            }
        }
    }
    latencies.sort_unstable();
    if let Some(last) = latencies.len().checked_sub(1) {
        let at = (last * 95).div_ceil(100);
        result.p95_latency_ms = latencies
            .get(at)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
    }
    speeds.sort_by(f64::total_cmp);
    result.median_tokens_per_second = speeds.get(speeds.len() / 2).copied();
    Ok(result)
}

#[cfg(test)]
#[path = "bench_translate_tests.rs"]
mod tests;
