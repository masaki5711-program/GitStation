//! The content translation (plan 23, ADR-0043, ADR-0039 Amendment
//! 2026-12-03): the worker's `translate` task translates merge request
//! titles, descriptions and notes (and wiki pages, P5) into the display
//! languages, one chunk at a time, in the gateway's `Idle` tier — only
//! while the GPU is idle and within the duty cycle and the day's budget
//! ([`forge_llm::idle`]).
//!
//! One [`Translator::step`]: the next due job (on-demand before backfill),
//! its source read again (gone: the job becomes `stale`; changed: the job
//! starts over with the new hash; no translation needed: `skipped`), the
//! chunks not cached yet, and for the first of them the idle gate, the
//! resident model (`/api/ps`) and one call. A refused answer
//! (`FG-LLM-0011`) or a failed call retries the job later (at most
//! `MAX_ATTEMPTS`). Every [`BACKFILL_PERIOD`] the backfill enqueues the
//! fields of merge requests open or updated within `backfill_days`.
//!
//! The gateway logs every failed call (with `request_id` and
//! `error_code`); this task logs a refused answer's subject once at info
//! (`forge.llm.translation_rejected`), a change of the hold reason
//! (`forge.llm.translate_held`, also kept for `forge doctor`) and its own
//! database failures once per streak. Translations are never fed to
//! another LLM call or decision.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use forge_core::config::llm_translate::TranslateConfig;
use forge_core::llm::translate::{self, Lang, Plan};
use forge_core::llm::{
    prepare, InputClass, InputLimits, InputPart, ModelRef, Purpose, SubjectKind,
};
use forge_core::{telemetry, MergeRequestId, RequestId};
use forge_db::llm::translate::{
    self as store, Job, JobState, NewTranslation, Origin, SubjectKind as JobKind,
};
use forge_db::Db;
use forge_errors::{ErrorCode, ForgeError};
use forge_llm::idle::{check_resident, CallOutcome, Hold, IdleConfig, IdleGate, Observation};
use forge_llm::ollama::ResidentProbe;
use forge_llm::{prompts, Gateway, IdleLimits, Submission};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::Instant;

/// The task's name in logs.
pub(crate) const NAME: &str = "llm_translate";
/// How often the backfill looks for merge requests.
pub(crate) const BACKFILL_PERIOD: Duration = Duration::from_secs(5 * 60);
/// The wait when nothing is due.
pub(crate) const IDLE_WAIT: Duration = Duration::from_secs(30);
/// The longest one hold sleeps before looking again (on-demand work and
/// the stop signal are noticed at least this often).
pub(crate) const MAX_HOLD_WAIT: Duration = Duration::from_secs(60);
/// A failed job is tried again after this, doubled per attempt (≤ 6 h).
pub(crate) const RETRY_BASE_SECS: i64 = 10 * 60;

/// The boxed future of [`Sources::text`].
pub(crate) type SourceFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Option<(String, InputClass)>, ForgeError>> + Send + 'a>>;

/// Where a job's source text is read again (never stored with the job).
pub(crate) trait Sources: Send + Sync {
    /// The field's text and class now (`None`: gone).
    fn text<'a>(&'a self, job: &'a Job) -> SourceFuture<'a>;
}

/// Merge requests from the database; wiki pages from git (P5).
pub(crate) struct DbSources {
    pub db: Db,
    pub wiki: Option<Arc<dyn Sources>>,
}

/// The text of `field` of a merge request's texts.
pub(crate) fn field_text(texts: &store::MrTexts, field: &str) -> Option<String> {
    match field {
        "title" => Some(texts.title.clone()), // clone: the job's own copy
        "description" => Some(texts.description.clone()), // clone: as above
        other => {
            let id: i64 = other.strip_prefix("note:")?.parse().ok()?;
            texts
                .notes
                .iter()
                .find(|(n, _)| *n == id)
                .map(|(_, b)| b.clone()) // clone: as above
        }
    }
}

impl Sources for DbSources {
    fn text<'a>(&'a self, job: &'a Job) -> SourceFuture<'a> {
        Box::pin(async move {
            match job.subject_kind {
                JobKind::MergeRequest => {
                    let Some(texts) =
                        store::mr_texts(&self.db, MergeRequestId::new(job.subject_id)).await?
                    else {
                        return Ok(None);
                    };
                    Ok(field_text(&texts, &job.field).map(|t| (t, InputClass::Internal)))
                }
                JobKind::WikiPage => match &self.wiki {
                    Some(w) => w.text(job).await,
                    None => Ok(None),
                },
            }
        })
    }
}

/// What the task needs besides its handles.
#[derive(Debug, Clone)]
pub(crate) struct Settings {
    pub cfg: TranslateConfig,
    /// `maintenance.window_time_zone` (the night window's clock).
    pub time_zone: String,
    pub model: ModelRef,
    pub num_ctx: u32,
}

impl Settings {
    fn gate(&self) -> IdleConfig {
        IdleConfig {
            duty_day_percent: self.cfg.duty_day_percent,
            duty_night_percent: self.cfg.duty_night_percent,
            night_start_min: self.cfg.night_start_min,
            night_end_min: self.cfg.night_end_min,
            quiet_after: self.cfg.quiet_after,
            daily_budget: self.cfg.daily_gpu,
            slowdown_factor: self.cfg.slowdown_factor(),
            ..IdleConfig::default()
        }
    }

    fn cap(&self) -> usize {
        usize::try_from(self.cfg.chunk_chars).unwrap_or(translate::MAX_CHUNK_CHARS)
    }
}

/// What one step did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    /// Nothing is due.
    Nothing,
    /// A job moved on (a chunk, a state).
    Worked,
    /// The idle gate holds: why, and how long to wait.
    Held(Hold, Duration),
}

/// The task's state between steps.
pub(crate) struct Translator {
    pub gateway: Gateway,
    pub db: Db,
    pub probe: Arc<dyn ResidentProbe>,
    pub sources: Arc<dyn Sources>,
    pub settings: Settings,
    pub gate: IdleGate,
    last_hold: Option<Hold>,
}

fn retry_after(attempts: i16) -> i64 {
    let factor = 1i64 << u32::try_from(attempts.clamp(0, 6)).unwrap_or(0);
    (RETRY_BASE_SECS * factor).min(6 * 60 * 60)
}

impl Translator {
    pub(crate) fn new(
        gateway: Gateway,
        db: Db,
        probe: Arc<dyn ResidentProbe>,
        sources: Arc<dyn Sources>,
        settings: Settings,
    ) -> Self {
        let gate = IdleGate::new(settings.gate());
        Self {
            gateway,
            db,
            probe,
            sources,
            settings,
            gate,
            last_hold: None,
        }
    }

    /// Enqueue the fields of merge requests the backfill finds (module
    /// docs); the number of merge requests looked at.
    pub(crate) async fn backfill(&self) -> Result<usize, ForgeError> {
        let days = i32::try_from(self.settings.cfg.backfill_days).unwrap_or(30);
        let found = store::backfill_merge_requests(&self.db, days, store::MAX_DUE).await?;
        for mr in &found {
            store::enqueue_merge_request(
                &self.db,
                mr.mr,
                &self.settings.cfg.languages,
                Origin::Backfill,
                None,
            )
            .await?;
        }
        Ok(found.len())
    }

    async fn observe(&self) -> Result<(Observation, bool), ForgeError> {
        let snap = self.gateway.idle_snapshot();
        let (minute, day) = store::local_clock(&self.db, &self.settings.time_zone).await?;
        let obs = Observation {
            paused: snap.paused,
            waiting: snap.waiting,
            running: snap.running,
            last_other_end: snap.last_other_end,
            kanflow: snap.kanflow,
            minute_of_day: minute,
            day,
        };
        let night = self.gate.config().is_night(minute);
        Ok((obs, night))
    }

    async fn held(&mut self, hold: Hold, wait: Duration, request_id: &RequestId) -> Step {
        if self.last_hold != Some(hold) {
            self.last_hold = Some(hold);
            tracing::info!(
                target: "forge_cli",
                event = "forge.llm.translate_held",
                request_id = %request_id,
                reason = hold.as_str(),
                wait_s = wait.as_secs(),
                "the content translation waits for an idle GPU"
            );
            if let Err(e) = store::note_hold(&self.db, hold.as_str()).await {
                telemetry::log_failure(
                    &e.with_context("task", NAME)
                        .with_context("step", "note_hold"),
                    request_id,
                );
            }
        }
        Step::Held(hold, wait)
    }

    /// One step (module docs).
    pub(crate) async fn step(&mut self, request_id: &RequestId) -> Result<Step, ForgeError> {
        let Some(mut job) = store::due(&self.db, 1).await?.into_iter().next() else {
            return Ok(Step::Nothing);
        };
        let Some((text, class)) = self.sources.text(&job).await? else {
            store::drop_job(&self.db, job.id).await?;
            return Ok(Step::Worked);
        };
        let hash = translate::sha256_hex(&text);
        if hash != job.source_sha256 {
            store::rebase(&self.db, job.id, &hash).await?;
            job.source_sha256 = hash;
        }
        let source = match translate::plan(&text, job.target) {
            Plan::Translate(l) => l,
            Plan::SameLanguage | Plan::Unknown => {
                store::set_state(&self.db, job.id, JobState::Skipped).await?;
                return Ok(Step::Worked);
            }
        };
        let todo = translate::work(&text, source, job.target, self.settings.cap());
        let keys: Vec<String> = todo.iter().map(|(k, _, _)| k.clone()).collect(); // clone: the job's list
        let cached = store::cached(
            &self.db,
            &keys,
            job.target,
            translate::PROMPT_VERSION,
            Some(&self.settings.model.digest),
        )
        .await?;
        let Some((key, chunk, from)) = todo.iter().find(|(k, _, _)| !cached.contains_key(k)) else {
            store::finish(&self.db, job.id, &keys).await?;
            return Ok(Step::Worked);
        };
        let (obs, night) = self.observe().await?;
        if let Err((hold, wait)) = self.gate.check(&obs, Instant::now()) {
            return Ok(self.held(hold, wait, request_id).await);
        }
        // Ollama cannot be asked: as good as not loaded — the hold says
        // `model_not_loaded` and the gateway's background task logs the
        // unreachable endpoint (FG-LLM-0001) once per streak.
        let resident = self
            .probe
            .resident(&self.settings.model.name)
            .await
            .ok()
            .flatten();
        if let Err((hold, wait)) = check_resident(
            resident.as_ref(),
            &self.settings.model,
            self.settings.num_ctx,
        ) {
            return Ok(self.held(hold, wait, request_id).await);
        }
        self.last_hold = None;
        self.translate_chunk(&job, key, chunk, *from, class, night, obs.day, request_id)
            .await?;
        Ok(Step::Worked)
    }

    #[allow(clippy::too_many_arguments)]
    async fn translate_chunk(
        &mut self,
        job: &Job,
        key: &str,
        chunk: &str,
        from: Lang,
        class: InputClass,
        night: bool,
        day: i64,
        request_id: &RequestId,
    ) -> Result<(), ForgeError> {
        let protected = translate::protect(chunk);
        let input = match prepare(
            vec![InputPart::new(
                "source",
                class,
                translate::user_message(&protected, from, job.target),
            )],
            &InputLimits::default(),
        ) {
            Ok(i) => i,
            Err(e) => {
                // Not given to any model (a secret that cannot be redacted,
                // FG-LLM-0005): the job gives up after its attempts.
                telemetry::log_failure(
                    &copy(&e)
                        .with_context("task", NAME)
                        .with_context("job_id", job.id),
                    request_id,
                );
                store::retry(&self.db, job.id, e.code().id(), retry_after(job.attempts)).await?;
                return Ok(());
            }
        };
        let (subject_kind, subject_id) = match job.subject_kind {
            JobKind::MergeRequest => (SubjectKind::MergeRequest, job.subject_id),
            JobKind::WikiPage => (SubjectKind::Project, job.subject_id),
        };
        let submission = Submission {
            purpose: Purpose::Translate,
            priority: None,
            subject_kind,
            subject_id: Some(subject_id),
            project: Some(job.project),
            requested_by: None,
            head_sha: None,
            deep_review: None,
            prompt: prompts::translate(),
            input,
            policy: forge_core::llm::OutputPolicy::default(),
            request_id: request_id.clone(), // clone: the submission owns it
        };
        let limits = IdleLimits {
            num_predict: self.settings.cfg.num_predict,
            timeout: self.settings.cfg.timeout,
        };
        let target = job.target;
        let called = self
            .gateway
            .submit_idle(submission, limits, |raw| {
                translate::check_answer(raw, &protected, from, target)
            })
            .await;
        let call = match called {
            Ok(Some(call)) => call,
            // Paused meanwhile: nothing was queued.
            Ok(None) => return Ok(()),
            // Another tier arrived while it waited (FG-LLM-0004), or the
            // record failed: logged by the gateway; the job waits.
            Err(e) => {
                store::retry(&self.db, job.id, e.code().id(), retry_after(job.attempts)).await?;
                return Ok(());
            }
        };
        let outcome = if call.timed_out {
            CallOutcome::TimedOut {
                elapsed: call.elapsed,
            }
        } else if call
            .result
            .as_ref()
            .is_err_and(|e| e.code() != ErrorCode::TranslationOutputInvalid)
        {
            CallOutcome::Failed {
                elapsed: call.elapsed,
            }
        } else {
            CallOutcome::Answered {
                elapsed: call.elapsed,
                timing: call.timing,
            }
        };
        self.gate.record(outcome, Instant::now(), night, day);
        match call.result {
            Ok(body) => {
                store::store(
                    &self.db,
                    &NewTranslation {
                        chunk_sha256: key.to_owned(),
                        source: from,
                        target,
                        prompt_version: translate::PROMPT_VERSION,
                        model: self.settings.model.name.clone(), // clone: the row owns it
                        model_digest: self.settings.model.digest.clone(), // clone: as above
                        body,
                        input_class: class,
                        llm_request_id: Some(call.llm_request_id),
                    },
                )
                .await?;
            }
            Err(e) => {
                if e.code() == ErrorCode::TranslationOutputInvalid {
                    tracing::info!(
                        target: "forge_cli",
                        event = "forge.llm.translation_rejected",
                        request_id = %request_id,
                        llm_request_id = call.llm_request_id,
                        subject_kind = job.subject_kind.as_str(),
                        subject_id = job.subject_id,
                        field = %job.field,
                        chunk_sha256 = key,
                        target_lang = target.as_str(),
                        prompt_version = translate::PROMPT_VERSION,
                        reason = %reason(&e),
                        "a translation was refused by the checks; the original is shown"
                    );
                }
                store::retry(&self.db, job.id, e.code().id(), retry_after(job.attempts)).await?;
            }
        }
        Ok(())
    }
}

fn reason(e: &ForgeError) -> String {
    e.context()
        .iter()
        .find(|(k, _)| *k == "reason")
        .map_or_else(|| "unknown".to_owned(), |(_, v)| v.clone())
}

/// `e`'s code and context, to log while `e` goes on.
pub(crate) fn copy(e: &ForgeError) -> ForgeError {
    let mut c = ForgeError::new(e.code());
    for (k, v) in e.context() {
        c = c.with_context(k, v);
    }
    c
}

/// Run the task until a stop is requested.
pub(crate) fn spawn(mut t: Translator, mut stop: watch::Receiver<bool>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut next_backfill = Instant::now();
        let mut failing: Option<ErrorCode> = None;
        if let Ok(used) = store::gpu_seconds_today(&t.db, &t.settings.time_zone).await {
            if let Ok((_, day)) = store::local_clock(&t.db, &t.settings.time_zone).await {
                t.gate.set_used(day, used);
            }
        }
        loop {
            if *stop.borrow() {
                return;
            }
            let request_id = RequestId::generate();
            if Instant::now() >= next_backfill {
                next_backfill = Instant::now() + BACKFILL_PERIOD;
                if let Err(e) = t.backfill().await {
                    if failing != Some(e.code()) {
                        failing = Some(e.code());
                        telemetry::log_failure(
                            &e.with_context("task", NAME)
                                .with_context("step", "backfill"),
                            &request_id,
                        );
                    }
                }
            }
            let wait = match t.step(&request_id).await {
                Ok(Step::Nothing) => IDLE_WAIT,
                Ok(Step::Worked) => {
                    failing = None;
                    Duration::from_millis(100)
                }
                Ok(Step::Held(_, wait)) => wait.clamp(Duration::from_secs(1), MAX_HOLD_WAIT),
                Err(e) => {
                    if failing != Some(e.code()) {
                        failing = Some(e.code());
                        telemetry::log_failure(&e.with_context("task", NAME), &request_id);
                    }
                    IDLE_WAIT
                }
            };
            tokio::select! {
                () = tokio::time::sleep(wait) => {}
                changed = stop.changed() => {
                    if changed.is_err() || *stop.borrow() {
                        return;
                    }
                }
            }
        }
    })
}

#[cfg(test)]
#[path = "translate_tests.rs"]
mod tests;
