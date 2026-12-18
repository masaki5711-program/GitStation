//! A merge request's content translations (plan 23, ADR-0043): what the
//! reader sees in a display language, and a person's request to translate.
//!
//! - [`crate::Review::translations`] (`MergeRequestRead`): every field —
//!   the title, the description, each note — with its state: `ready` (the
//!   whole translation, put together from the cached chunks with the same
//!   chunking as the worker), `pending` (chunks missing, a job will make
//!   them), `unavailable` (the job gave up, or translation is off),
//!   `same_language`, `skipped` (too short or mixed to tell), or
//!   `withheld` (a confidential source read by an agent token, an act-as
//!   request or `Forge-Context-Audience: agent`: no body — as the AI first
//!   pass, `forge_auth::authorize_advice`). Reading writes nothing.
//! - [`crate::Review::request_translations`] (`TranslationRequest`, people
//!   only): enqueue references to the fields (idempotent: a field already
//!   queued or done for its text is untouched), at most
//!   [`MAX_REQUESTS_PER_MINUTE`] new jobs a minute per person
//!   (`FG-WEB-0010`).
//!
//! A translation is shown, never acted on: it is not fed to any LLM call,
//! notification, reference or decision.

use std::collections::HashMap;

use forge_core::llm::translate::{self, Assembled, Lang};
use forge_core::llm::InputClass;
use forge_db::llm::translate::{self as store, JobState, SubjectKind};
use forge_errors::{ErrorCode, ForgeError};

/// The jobs one person may cause in a minute.
pub const MAX_REQUESTS_PER_MINUTE: i64 = 30;
/// The label every translation carries.
pub const MACHINE_LABEL: &str = "機械翻訳 (AI) / Machine translation (AI)";

/// The translation's settings (`llm.translate.*`, set by `forge serve`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranslateSettings {
    /// `llm.enabled` and `llm.translate.enabled`.
    pub enabled: bool,
    pub chunk_chars: usize,
    pub languages: Vec<Lang>,
}

impl Default for TranslateSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            chunk_chars: 600,
            languages: Lang::ALL.to_vec(),
        }
    }
}

/// One field's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldState {
    Ready,
    Pending,
    Unavailable,
    SameLanguage,
    Skipped,
    Withheld,
    /// A wiki page or document too large to translate (plan 23 phase 2):
    /// shown as it is, said so.
    TooLarge,
}

impl FieldState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Pending => "pending",
            Self::Unavailable => "unavailable",
            Self::SameLanguage => "same_language",
            Self::Skipped => "skipped",
            Self::Withheld => "withheld",
            Self::TooLarge => "too_large",
        }
    }
}

/// One field as the reader sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldView {
    /// `title`, `description` or `note:<id>`.
    pub field: String,
    pub state: FieldState,
    pub source_lang: Option<Lang>,
    /// The translation (`ready` only).
    pub body: Option<String>,
    pub model: Option<String>,
    pub prompt_version: Option<i32>,
    /// The newest chunk's time (UTC).
    pub translated_at: Option<String>,
}

/// `GET …/translations`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranslationsView {
    pub iid: i64,
    pub lang: Lang,
    pub enabled: bool,
    pub fields: Vec<FieldView>,
}

/// Put one field together (pure): the chunk rows by hash, this merge
/// request's own job for the field, whether translation runs, and whether
/// the reader is an agent.
///
/// A field is `ready` only when **its own** job is done for exactly this
/// text (the job's source hash): a translation cached for another subject
/// is never shown as this one's, and its time and model are the job's, so
/// a reader learns nothing about other projects from the shared cache. The
/// class is the higher of the job's (the source the worker read) and the
/// chunks'.
#[allow(clippy::too_many_arguments)] // the pure parts of one field, named
pub fn field_view(
    field: &str,
    text: &str,
    lang: Lang,
    cap: usize,
    rows: &HashMap<String, store::ChunkRow>,
    job: Option<&store::Job>,
    enabled: bool,
    agent_reader: bool,
) -> FieldView {
    let own_done = job.is_some_and(|j| {
        j.state == JobState::Done && j.source_sha256 == translate::sha256_hex(text)
    });
    let mut view = FieldView {
        field: field.to_owned(),
        state: FieldState::Pending,
        source_lang: None,
        body: None,
        model: None,
        prompt_version: None,
        translated_at: None,
    };
    match translate::assemble(text, lang, cap, |k| rows.get(k).map(|r| r.body.as_str())) {
        Assembled::SameLanguage => view.state = FieldState::SameLanguage,
        Assembled::Skipped => view.state = FieldState::Skipped,
        Assembled::Ready { source, .. } | Assembled::Missing { source, .. } if !own_done => {
            view.source_lang = Some(source);
            view.state = if !enabled || job.is_some_and(|j| j.state == JobState::Failed) {
                FieldState::Unavailable
            } else {
                FieldState::Pending
            };
        }
        Assembled::Missing { source, .. } => {
            // Done, but a chunk is gone (swept with the cache): the job
            // expires with it and the backfill asks again; never a poll
            // that cannot end.
            view.source_lang = Some(source);
            view.state = FieldState::Unavailable;
        }
        Assembled::Ready { source, body } => {
            view.source_lang = Some(source);
            let used: Vec<&store::ChunkRow> = translate::work(text, source, lang, cap)
                .iter()
                .filter_map(|(k, _, _)| rows.get(k))
                .collect();
            let job_class = job.map_or(InputClass::Confidential, |j| j.input_class);
            let class = InputClass::of_parts(used.iter().map(|r| r.input_class).chain([job_class]));
            view.model = job.and_then(|j| j.model.clone()); // clone: the view owns it
            view.prompt_version = Some(translate::PROMPT_VERSION);
            view.translated_at = job.map(|j| j.updated_at.clone()); // clone: as above
            if agent_reader && !class.shown_to_agents() {
                view.state = FieldState::Withheld;
            } else {
                view.state = FieldState::Ready;
                view.body = Some(body);
            }
        }
    }
    view
}

impl crate::Review {
    /// The translation settings `forge serve` gives (default: off).
    #[must_use]
    pub fn with_translation(mut self, settings: TranslateSettings) -> Self {
        self.translate = settings;
        self
    }

    /// `GET …/merge-requests/{iid}/translations?lang=` (module docs).
    pub async fn translations(
        &self,
        proof: &forge_auth::Authorized<forge_auth::MergeRequestCtx>,
        lang: Lang,
        declared_agent: bool,
    ) -> Result<TranslationsView, ForgeError> {
        use forge_auth::{authorize_advice, Action, AdviceReader, ResourceCtx as _};
        if proof.action() != Action::MergeRequestRead {
            return Err(ForgeError::new(ErrorCode::Internal)
                .with_context("reason", "proof_action_mismatch")
                .with_context("action", proof.action().name()));
        }
        let (project, Some(iid)) = *proof.id() else {
            return Err(
                ForgeError::new(ErrorCode::Internal).with_context("reason", "proof_shape_mismatch")
            );
        };
        let mr = forge_db::review::get(&self.db, project, iid)
            .await?
            .ok_or_else(|| {
                ForgeError::new(ErrorCode::Internal)
                    .with_context("reason", "decided_merge_request_missing")
            })?;
        let reader = authorize_advice(
            proof.principal(),
            Action::MergeRequestRead,
            &proof.ctx().resource(),
            declared_agent,
        )?;
        let texts = store::mr_texts(&self.db, mr.id).await?.ok_or_else(|| {
            ForgeError::new(ErrorCode::Internal)
                .with_context("reason", "decided_merge_request_missing")
        })?;
        let cap = self.translate.chunk_chars;
        let fields = texts.fields();
        let mut keys = Vec::new();
        for (_, text) in &fields {
            if let translate::Plan::Translate(source) = translate::plan(text, lang) {
                keys.extend(
                    translate::work(text, source, lang, cap)
                        .into_iter()
                        .map(|w| w.0),
                );
            }
        }
        keys.sort();
        keys.dedup();
        let rows = store::chunk_rows(&self.db, &keys, lang, translate::PROMPT_VERSION).await?;
        let jobs: HashMap<String, store::Job> =
            store::jobs_of(&self.db, SubjectKind::MergeRequest, mr.id.get(), lang)
                .await?
                .into_iter()
                .map(|j| (j.field.clone(), j)) // clone: the map's key
                .collect();
        let agent = reader == AdviceReader::Agent;
        Ok(TranslationsView {
            iid,
            lang,
            enabled: self.translate.enabled,
            fields: fields
                .iter()
                .map(|(field, text)| {
                    field_view(
                        field,
                        text,
                        lang,
                        cap,
                        &rows,
                        jobs.get(field),
                        self.translate.enabled,
                        agent,
                    )
                })
                .collect(),
        })
    }

    /// `POST …/merge-requests/{iid}/translations/requests` (module docs):
    /// the jobs written or moved ahead (0: everything was already asked).
    pub async fn request_translations(
        &self,
        proof: &forge_auth::Authorized<forge_auth::MergeRequestCtx>,
        lang: Lang,
    ) -> Result<usize, ForgeError> {
        use forge_auth::Action;
        if proof.action() != Action::TranslationRequest {
            return Err(ForgeError::new(ErrorCode::Internal)
                .with_context("reason", "proof_action_mismatch")
                .with_context("action", proof.action().name()));
        }
        let (project, Some(iid)) = *proof.id() else {
            return Err(
                ForgeError::new(ErrorCode::Internal).with_context("reason", "proof_shape_mismatch")
            );
        };
        if !self.translate.enabled {
            return Ok(0);
        }
        if !self.translate.languages.contains(&lang) {
            return Err(ForgeError::new(ErrorCode::RequestInvalid)
                .with_context("param", "lang")
                .with_context("reason", "language_not_configured"));
        }
        let user = proof.principal().user().ok_or_else(|| {
            ForgeError::new(ErrorCode::Internal).with_context("reason", "request_without_user")
        })?;
        let mr = forge_db::review::get(&self.db, project, iid)
            .await?
            .ok_or_else(|| {
                ForgeError::new(ErrorCode::Internal)
                    .with_context("reason", "decided_merge_request_missing")
            })?;
        // Counted and written in one transaction: at most the allowance.
        let done =
            store::request_merge_request(&self.db, mr.id, &[lang], user, MAX_REQUESTS_PER_MINUTE)
                .await?;
        if done.limited && done.written == 0 {
            return Err(ForgeError::new(ErrorCode::RateLimited)
                .with_context("reason", "translation_requests")
                .with_context("retry_after_s", 60));
        }
        Ok(done.written)
    }
}

#[path = "translations_docs.rs"]
pub mod docs;

#[cfg(test)]
#[path = "translations_tests.rs"]
mod tests;
