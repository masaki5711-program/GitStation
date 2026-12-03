//! The auto-merge AI risk layer, in shadow (plan 22 stage 1, ADR-0017
//! Amendment 2026-12-02): every [`PERIOD`], while the gateway runs
//! (`llm.enabled`) and is neither paused nor stopped, the open non-draft
//! merge requests of projects whose auto-merge acts (`conditional`, or
//! `full` while the instance allows it) whose head has no record yet
//! (`forge_db::llm::merge_risk::risk_candidates`, at most 20 a pass, at
//! most [`MAX_IN_FLIGHT`] at once) are each assessed by their own task
//! ([`assess_one`]):
//!
//! 1. the input is read like the first pass's ([`ReviewSource`]: the diff
//!    `merge base..head` and the confidential paths at both ends — a
//!    failure to read those makes every path confidential, fail closed);
//! 2. the files are filtered (`forge_review::ai_risk::risk_files`) and the
//!    hunks chosen within the context budget of `llm.num_ctx`, rule-adjacent
//!    first (`forge_core::llm::merge_risk::select`); nothing to send →
//!    `empty`; an input that cannot be sent (`FG-LLM-0005`) → `refused`;
//! 3. the gateway is asked at the autofix tier (below a merge request
//!    review) with the `merge_risk` prompt, and the answer checked by
//!    `merge_risk::check_answer` (retried once when invalid);
//! 4. the record is written: `assessed` with its level (and `partial` when
//!    a hunk was left out or cut), or `unavailable` (`FG-LLM-0009` with the
//!    gateway's code as `cause_code`; also when the model reports as many
//!    prompt tokens as `num_ctx` minus the answer's reserve — the input may
//!    have been cut silently, cause `FG-LLM-0005`) — never `ok` for a
//!    failure, never a stop of its own. An `unavailable` head is asked
//!    again with a growing wait, at most 3 attempts
//!    (`forge_db::llm::merge_risk`). Paused: nothing is written; the head
//!    is asked on a later pass.
//!
//! Auto-merge does **not** read the record (shadow): `forge_review::merges::
//! auto` still gives the AI layer `None`. The gateway logs its own failures;
//! this task logs what it recorded (`forge.llm.merge_risk_recorded`),
//! `FG-LLM-0009` (warn) and `FG-LLM-0010` (info) once per record, and its
//! own failures (a read, a write) once each with `task=merge_risk`.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use forge_core::llm::merge_risk::{self as risk, Assessment, RiskOutcome};
use forge_core::llm::{InputClass, Purpose, ReviewMode, SubjectKind};
use forge_core::{telemetry, RequestId};
use forge_db::llm::merge_risk::{NewRiskRecord, RiskCandidate, MAX_RISK_CANDIDATES};
use forge_db::llm::review::ReviewCandidate;
use forge_db::Db;
use forge_errors::{ErrorCode, ForgeError};
use forge_llm::{Gateway, Submission};
use tokio::sync::watch;
use tokio::task::{JoinHandle, JoinSet};

use super::ai_review::{Load, ReviewSource};

/// The task name in the logs.
pub(crate) const NAME: &str = "merge_risk";
/// How often it looks for heads to assess.
pub(crate) const PERIOD: Duration = Duration::from_secs(60);
/// Assessments waiting in the gateway at once (below the reviews' 20: the
/// gateway runs one at a time and reviews go first).
pub(crate) const MAX_IN_FLIGHT: usize = 5;
/// One write of the record.
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// Reading the input (the merge request, the diff, the marks).
const LOAD_TIMEOUT: Duration = Duration::from_secs(60);

/// What one assessment did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Assessed {
    /// A record was written with this outcome.
    Recorded(RiskOutcome),
    /// The head already had a record (another worker): nothing written.
    AlreadyRecorded,
    /// Not ready yet (the version job): asked on a later pass.
    NotReady,
    /// The merge request moved on (or closed) since the candidates were read.
    Discarded,
    /// The gateway is paused: nothing written, asked on a later pass.
    Paused,
}

/// The first pass's loader reads by a review candidate; the mode is not
/// read by it.
fn as_review(c: &RiskCandidate) -> ReviewCandidate {
    ReviewCandidate {
        mr: c.mr,
        project: c.project,
        iid: c.iid,
        head_sha: c.head_sha.clone(), // clone: the loader's own candidate
        mode: ReviewMode::Off,
    }
}

fn logged(e: ForgeError, c: &RiskCandidate, request_id: &RequestId, step: &str) -> ForgeError {
    let e = e
        .with_context("task", NAME)
        .with_context("step", step)
        .with_context("merge_request_id", c.mr.get())
        .with_context("project_id", c.project.get())
        .with_context("head_sha", &c.head_sha);
    telemetry::log_failure(&e, request_id);
    e
}

/// A record of `c` without an answer.
fn bare(c: &RiskCandidate, outcome: RiskOutcome, request_id: &RequestId) -> NewRiskRecord {
    NewRiskRecord {
        mr: c.mr,
        project: c.project,
        head_sha: c.head_sha.clone(), // clone: the record owns it
        prompt_version: forge_llm::prompts::merge_risk().version,
        outcome,
        level: None,
        class: None,
        evidence: serde_json::Value::Array(Vec::new()),
        dropped_evidence: 0,
        downgraded: false,
        input_class: InputClass::Internal,
        hunks_sent: 0,
        hunks_left_out: 0,
        adjacent_left_out: 0,
        hunk_cut: false,
        partial: false,
        error_code: None,
        cause_code: None,
        llm_request_id: None,
        model: None,
        request_id: request_id.as_str().to_owned(),
    }
}

fn count(n: usize) -> i32 {
    i32::try_from(n).unwrap_or(i32::MAX)
}

/// Write `r` and log what was recorded.
async fn write(
    db: &Db,
    c: &RiskCandidate,
    request_id: &RequestId,
    r: &NewRiskRecord,
) -> Result<Assessed, ForgeError> {
    let written =
        match tokio::time::timeout(WRITE_TIMEOUT, forge_db::llm::merge_risk::record(db, r)).await {
            Ok(Ok(written)) => written,
            Ok(Err(e)) => return Err(logged(e, c, request_id, "record")),
            Err(_) => {
                return Err(logged(
                    ForgeError::new(ErrorCode::RequestTimeout)
                        .with_context("operation", "merge_risk_record")
                        .with_context("timeout_ms", WRITE_TIMEOUT.as_millis()),
                    c,
                    request_id,
                    "record",
                ))
            }
        };
    tracing::info!(
        target: "forge_cli",
        event = "forge.llm.merge_risk_recorded",
        request_id = %request_id,
        merge_request_id = c.mr.get(),
        project_id = c.project.get(),
        head_sha = %c.head_sha,
        outcome = r.outcome.as_str(),
        level = r.level.map(|l| l.as_str()),
        class = r.class.map(|k| k.as_str()),
        dropped_evidence = r.dropped_evidence,
        downgraded = r.downgraded,
        hunks_sent = r.hunks_sent,
        hunks_left_out = r.hunks_left_out,
        error_code = r.error_code.as_deref(),
        cause_code = r.cause_code.as_deref(),
        written,
        shadow = true,
        "the AI merge risk of a merge request head was recorded (shadow: auto-merge does not read it)"
    );
    Ok(if written {
        Assessed::Recorded(r.outcome)
    } else {
        Assessed::AlreadyRecorded
    })
}

/// Assess one head (module docs). `Err` only when the record could not be
/// written (already logged); the LLM's failure is a written `unavailable`.
pub(crate) async fn assess_one(
    gateway: &Gateway,
    db: &Db,
    source: &dyn ReviewSource,
    c: &RiskCandidate,
    request_id: &RequestId,
) -> Result<Assessed, ForgeError> {
    let review = as_review(c);
    let loaded = match tokio::time::timeout(LOAD_TIMEOUT, source.load(&review, request_id)).await {
        Ok(Ok(load)) => load,
        Ok(Err(e)) => {
            // Not the AI's failure: the head is recorded `refused` with the
            // read's code (asked again on its next head, never in a loop).
            let e = logged(e, c, request_id, "load");
            let mut r = bare(c, RiskOutcome::Refused, request_id);
            r.error_code = Some(e.code().id().to_owned());
            return write(db, c, request_id, &r).await;
        }
        Err(_) => {
            let e = logged(
                ForgeError::new(ErrorCode::RequestTimeout)
                    .with_context("operation", "merge_risk_load")
                    .with_context("timeout_ms", LOAD_TIMEOUT.as_millis()),
                c,
                request_id,
                "load",
            );
            let mut r = bare(c, RiskOutcome::Refused, request_id);
            r.error_code = Some(e.code().id().to_owned());
            return write(db, c, request_id, &r).await;
        }
    };
    let loaded = match loaded {
        Load::Ready(l) => l,
        Load::NotReady => return Ok(Assessed::NotReady),
        Load::Moved => return Ok(Assessed::Discarded),
        Load::NoCommonHistory => {
            return write(db, c, request_id, &bare(c, RiskOutcome::Empty, request_id)).await
        }
    };
    let given = forge_review::ai_risk::risk_files(&loaded.diff, |p| loaded.marks.contains(p));
    let num_ctx = gateway.config().num_ctx;
    let budget = risk::budget_chars(num_ctx);
    let selected = risk::select(&given.files, budget);
    if selected.hunks_total == 0 {
        return write(db, c, request_id, &bare(c, RiskOutcome::Empty, request_id)).await;
    }
    if selected.hunks_sent == 0 {
        // Not even one line of the first hunk fits (a minified line): the
        // input cannot be sent — `refused`, never `empty`.
        let e = logged(
            ForgeError::new(ErrorCode::LlmInputRefused)
                .with_context("reason", "too_large")
                .with_context("budget_chars", budget),
            c,
            request_id,
            "select",
        );
        let mut r = bare(c, RiskOutcome::Refused, request_id);
        r.error_code = Some(e.code().id().to_owned());
        r.hunks_left_out = count(selected.left_out);
        r.adjacent_left_out = count(selected.adjacent_left_out);
        r.partial = true;
        return write(db, c, request_id, &r).await;
    }
    let input = match risk::risk_input(&selected, budget) {
        Ok(input) => input,
        Err(e) => {
            let e = logged(e, c, request_id, "prepare");
            let mut r = bare(c, RiskOutcome::Refused, request_id);
            r.error_code = Some(e.code().id().to_owned());
            r.hunks_left_out = count(selected.hunks_total);
            return write(db, c, request_id, &r).await;
        }
    };
    let input_class = input.class();
    let prompt = forge_llm::prompts::merge_risk();
    let asked = gateway
        .submit_with(
            Submission {
                purpose: Purpose::MergeRisk,
                priority: None,
                subject_kind: SubjectKind::MergeRequest,
                subject_id: Some(c.mr.get()),
                project: Some(c.project),
                requested_by: None,
                head_sha: Some(c.head_sha.clone()), // clone: the request names it
                deep_review: None,
                prompt,
                input,
                policy: forge_core::llm::OutputPolicy::default(),
                request_id: request_id.clone(), // clone: the submission owns it
            },
            risk::check_answer,
        )
        .await;
    let mut r = NewRiskRecord {
        input_class,
        hunks_sent: count(selected.hunks_sent),
        hunks_left_out: count(selected.left_out),
        adjacent_left_out: count(selected.adjacent_left_out),
        hunk_cut: selected.cut,
        partial: selected.partial(),
        model: Some(gateway.config().model.name.clone()), // clone: the record owns it
        ..bare(c, RiskOutcome::Assessed, request_id)
    };
    match asked {
        Ok(None) => {
            tracing::info!(
                target: "forge_cli",
                event = "forge.llm.merge_risk_paused",
                request_id = %request_id,
                merge_request_id = c.mr.get(),
                head_sha = %c.head_sha,
                "the LLM gateway is paused; the head is asked on a later pass"
            );
            Ok(Assessed::Paused)
        }
        Ok(Some(checked)) if risk::context_overflowed(checked.input_tokens, num_ctx) => {
            // The provider may have cut the input silently: the answer is
            // not trusted (never `assessed`, never `ok`).
            let cause = ForgeError::new(ErrorCode::LlmInputRefused)
                .with_context("reason", "context_overflow")
                .with_context("input_tokens", checked.input_tokens)
                .with_context("num_ctx", num_ctx);
            let e = risk::unavailable(&cause)
                .with_context("task", NAME)
                .with_context("reason", "context_overflow")
                .with_context("input_tokens", checked.input_tokens)
                .with_context("num_ctx", num_ctx)
                .with_context("merge_request_id", c.mr.get())
                .with_context("head_sha", &c.head_sha)
                .with_context("llm_request_id", checked.llm_request_id);
            telemetry::log_failure(&e, request_id);
            r.outcome = RiskOutcome::Unavailable;
            r.error_code = Some(e.code().id().to_owned());
            r.cause_code = Some(cause.code().id().to_owned());
            r.llm_request_id = Some(checked.llm_request_id);
            write(db, c, request_id, &r).await
        }
        Ok(Some(checked)) => {
            let a: &Assessment = &checked.value;
            if let Some(note) = a.evidence_note() {
                telemetry::log_failure(
                    &note
                        .with_context("task", NAME)
                        .with_context("merge_request_id", c.mr.get())
                        .with_context("head_sha", &c.head_sha)
                        .with_context("llm_request_id", checked.llm_request_id),
                    request_id,
                );
            }
            r.level = Some(a.level);
            r.class = a.class;
            r.evidence = a.evidence_json();
            r.dropped_evidence = count(a.dropped_evidence);
            r.downgraded = a.downgraded;
            r.llm_request_id = Some(checked.llm_request_id);
            write(db, c, request_id, &r).await
        }
        Err(cause) => {
            // The gateway logged the cause; FG-LLM-0009 is this layer's.
            let e = risk::unavailable(&cause)
                .with_context("task", NAME)
                .with_context("merge_request_id", c.mr.get())
                .with_context("head_sha", &c.head_sha);
            telemetry::log_failure(&e, request_id);
            r.outcome = RiskOutcome::Unavailable;
            r.error_code = Some(e.code().id().to_owned());
            r.cause_code = Some(cause.code().id().to_owned());
            write(db, c, request_id, &r).await
        }
    }
}

/// The heads one pass starts (not running already), at most
/// [`MAX_IN_FLIGHT`] in all. Nothing while the gateway is paused or
/// stopped.
pub(crate) async fn candidates(
    gateway: &Gateway,
    db: &Db,
    in_flight: &InFlight,
) -> Result<Vec<RiskCandidate>, ForgeError> {
    if gateway.is_paused() || gateway.is_stopped() {
        return Ok(Vec::new());
    }
    let found = forge_db::llm::merge_risk::risk_candidates(
        db,
        MAX_RISK_CANDIDATES,
        forge_llm::prompts::merge_risk().version,
    )
    .await?;
    let mut running = in_flight.lock();
    let mut out = Vec::new();
    for c in found {
        if running.len() >= MAX_IN_FLIGHT {
            break;
        }
        if running.insert((c.mr.get(), c.head_sha.clone())) {
            // clone: the set keys by an owned head
            out.push(c);
        }
    }
    Ok(out)
}

/// The heads being assessed now (this process). A poisoned lock is still
/// read (the set is only keys).
#[derive(Debug, Default)]
pub(crate) struct InFlight(Mutex<HashSet<(i64, String)>>);

impl InFlight {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashSet<(i64, String)>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Removes its head from [`InFlight`] when the assessment ends — also when
/// it panics or is aborted at shutdown.
struct Running {
    set: Arc<InFlight>,
    key: (i64, String),
}

impl Drop for Running {
    fn drop(&mut self) {
        self.set.lock().remove(&self.key);
    }
}

/// Run a pass every [`PERIOD`] until `stop`; each head in its own task of
/// one [`JoinSet`], aborted on `stop` (a cut assessment wrote nothing and is
/// asked again). A task that panicked is logged once with `task=merge_risk`.
pub(crate) fn spawn(
    gateway: Gateway,
    db: Db,
    source: Arc<dyn ReviewSource>,
    mut stop: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let in_flight: Arc<InFlight> = Arc::default();
        let mut tasks: JoinSet<()> = JoinSet::new();
        let mut failing: Option<ErrorCode> = None;
        loop {
            if *stop.borrow() {
                tasks.abort_all();
                return;
            }
            let request_id = RequestId::generate();
            while let Some(done) = tasks.try_join_next() {
                if let Err(e) = done {
                    if e.is_panic() {
                        telemetry::log_failure(
                            &ForgeError::new(ErrorCode::Internal)
                                .with_context("task", NAME)
                                .with_context("reason", "merge_risk_task_panicked"),
                            &request_id,
                        );
                    }
                }
            }
            match candidates(&gateway, &db, &in_flight).await {
                Ok(found) => {
                    failing = None;
                    for c in found {
                        let running = Running {
                            set: Arc::clone(&in_flight),
                            key: (c.mr.get(), c.head_sha.clone()), // clone: the key
                        };
                        let (gateway, db, source) = (
                            gateway.clone(), // clone: the task's own handle
                            db.clone(),      // clone: the task's own pool handle
                            Arc::clone(&source),
                        );
                        tasks.spawn(async move {
                            let _running = running;
                            let request_id = RequestId::generate();
                            // Failures were logged where they happened.
                            let _logged =
                                assess_one(&gateway, &db, &*source, &c, &request_id).await;
                        });
                    }
                }
                Err(e) => {
                    if failing != Some(e.code()) {
                        failing = Some(e.code());
                        telemetry::log_failure(&e.with_context("task", NAME), &request_id);
                    }
                }
            }
            tokio::select! {
                () = tokio::time::sleep(PERIOD) => {}
                changed = stop.changed() => {
                    if changed.is_err() || *stop.borrow() {
                        tasks.abort_all();
                        return;
                    }
                }
            }
        }
    })
}

#[cfg(test)]
#[path = "merge_risk_tests.rs"]
mod tests;
