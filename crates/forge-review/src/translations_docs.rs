//! The machine translation of a wiki page or a plan 13 document (plan 23
//! phase 2, ADR-0043 Amendment 2026-12-18), read with the project's browse
//! (`RepoBrowse`: whoever may read the files reads their translation) and
//! asked for with `TranslationRequest` (people only).
//!
//! - The source is the knowledge search's document row at the default
//!   branch's tip (`forge_db::llm::translate::docs`): the answer names the
//!   commit it is of (`commit`), so a screen showing another revision (or a
//!   tip the index has not caught up with) shows the original.
//! - A wiki page is one field (`page:<path>`, asked on a wiki project
//!   only); a document is one field per level-2 section (`doc:<id>#<n>`,
//!   with the section's heading).
//! - A person's translation (`<id>.<lang>.md`) wins: `human` is set and no
//!   field is answered (the screen reads `?lang=` as before).
//! - **Confidential**: a person who may browse reads it (on-prem, ADR-0043
//!   Amendment 2026-12-18). For an agent token, an act-as request or
//!   `Forge-Context-Audience: agent` a source confidential at the tip is
//!   answered as one that is not there (`FG-REPO-0005`, as the document
//!   API answers it, plan 06 D-5: no existence oracle), and a translation
//!   made from a confidential source is `withheld`.
//! - Too large to translate: every field is `too_large` (never pending).

use std::collections::HashMap;

use forge_auth::{
    authorize_advice, Action, AdviceReader, Authorized, ProjectCtx, ResourceCtx as _,
};
use forge_core::llm::translate::{self, Lang};
use forge_core::llm::InputClass;
use forge_db::llm::translate::docs::{self as store_docs, Source};
use forge_db::llm::translate::{self as store, SubjectKind};
use forge_errors::{ErrorCode, ForgeError};

use super::{field_view, FieldState, FieldView, MAX_REQUESTS_PER_MINUTE};

/// The longest wiki page path a route takes (the job's field carries it).
pub use forge_db::llm::translate::docs::MAX_PATH_CHARS;

/// Which source a route names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceRef {
    /// A page of a wiki project, by its path at the tip.
    WikiPage { path: String },
    /// A document, by its id.
    Document { id: String },
}

/// One field of a wiki page or document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceField {
    pub view: FieldView,
    /// The section's level-2 heading (documents; `None` before the first
    /// one and for a wiki page).
    pub heading: Option<String>,
}

/// `GET …/wiki/translations` and `GET …/documents/{id}/machine-translation`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceView {
    pub lang: Lang,
    pub enabled: bool,
    /// The source's path at the tip (`None`: not in the index yet).
    pub path: Option<String>,
    /// The default-branch commit the index holds (`None`: none yet).
    pub commit: Option<String>,
    /// A person translated it into `lang`: read that instead.
    pub human: bool,
    pub fields: Vec<SourceField>,
}

fn not_found(reason: &'static str, project: forge_core::ProjectId) -> ForgeError {
    ForgeError::new(ErrorCode::NotFound)
        .with_context("reason", reason)
        .with_context("project_id", project.get())
}

fn mismatch(proof_action: Action) -> ForgeError {
    ForgeError::new(ErrorCode::Internal)
        .with_context("reason", "proof_action_mismatch")
        .with_context("action", proof_action.name())
}

/// The kind and source `target` names in `project` (a wiki page is asked
/// on a wiki only: `FG-REPO-0005 reason=not_a_wiki` otherwise).
async fn load(
    db: &forge_db::Db,
    project: forge_core::ProjectId,
    target: &SourceRef,
) -> Result<(SubjectKind, Option<Source>), ForgeError> {
    match target {
        SourceRef::WikiPage { path } => {
            if !store_docs::is_wiki(db, project).await? {
                return Err(not_found("not_a_wiki", project));
            }
            Ok((
                SubjectKind::WikiPage,
                store_docs::source_at(db, project, path).await?,
            ))
        }
        SourceRef::Document { id } => Ok((
            SubjectKind::Document,
            store_docs::source_of_id(db, project, id).await?,
        )),
    }
}

/// The fields of `src` in `lang` (pure): the chunk rows by hash, the
/// subject's own jobs by field, whether translation runs, and whether the
/// reader is an agent. The class is also the source's class now (a page
/// marked confidential after it was translated is withheld from agents).
#[allow(clippy::too_many_arguments)] // the pure parts of one view, named
pub fn source_fields(
    kind: SubjectKind,
    src: &Source,
    lang: Lang,
    cap: usize,
    rows: &HashMap<String, store::ChunkRow>,
    jobs: &HashMap<String, store::Job>,
    enabled: bool,
    agent_reader: bool,
) -> Vec<SourceField> {
    store_docs::fields(kind, src)
        .into_iter()
        .map(|f| {
            let mut view = field_view(
                &f.field,
                &f.text,
                lang,
                cap,
                rows,
                jobs.get(&f.field),
                enabled,
                agent_reader,
            );
            if src.too_large {
                view.state = FieldState::TooLarge;
                view.body = None;
                view.model = None;
                view.translated_at = None;
                view.prompt_version = None;
            } else if view.state == FieldState::Ready
                && agent_reader
                && !src.class.shown_to_agents()
            {
                view.state = FieldState::Withheld;
                view.body = None;
            }
            SourceField {
                view,
                heading: f.heading,
            }
        })
        .collect()
}

impl crate::Review {
    /// `GET` a wiki page's or document's machine translation (module docs).
    pub async fn source_translations(
        &self,
        proof: &Authorized<ProjectCtx>,
        target: &SourceRef,
        lang: Lang,
        declared_agent: bool,
    ) -> Result<SourceView, ForgeError> {
        if proof.action() != Action::RepoBrowse {
            return Err(mismatch(proof.action()));
        }
        let project = *proof.id();
        let reader = authorize_advice(
            proof.principal(),
            Action::RepoBrowse,
            &proof.ctx().resource(),
            declared_agent,
        )?;
        let agent = reader == AdviceReader::Agent;
        let (kind, src) = load(&self.db, project, target).await?;
        let commit = store_docs::indexed_commit(&self.db, project).await?;
        let mut view = SourceView {
            lang,
            enabled: self.translate.enabled,
            path: None,
            commit,
            human: false,
            fields: Vec::new(),
        };
        let Some(src) = src else {
            return Ok(view);
        };
        if agent && src.class == InputClass::Confidential {
            // As the document API answers an agent (plan 06 D-5).
            return Err(not_found("doc_confidential", project));
        }
        view.path = Some(src.path.clone()); // clone: the view owns its copy
        if let Some(id) = store_docs::original_id(&src.path) {
            if store_docs::human_languages(&self.db, project, id)
                .await?
                .contains(&lang)
            {
                view.human = true;
                return Ok(view);
            }
        }
        let cap = self.translate.chunk_chars;
        let fields = store_docs::fields(kind, &src);
        let mut keys = Vec::new();
        if !src.too_large {
            for f in &fields {
                if let translate::Plan::Translate(source) = translate::plan(&f.text, lang) {
                    keys.extend(
                        translate::work(&f.text, source, lang, cap)
                            .into_iter()
                            .map(|w| w.0),
                    );
                }
            }
        }
        keys.sort();
        keys.dedup();
        let rows = store::chunk_rows(&self.db, &keys, lang, translate::PROMPT_VERSION).await?;
        let names: Vec<String> = fields.iter().map(|f| f.field.clone()).collect(); // clone: bound
        let jobs: HashMap<String, store::Job> =
            store_docs::jobs_of_fields(&self.db, kind, project.get(), lang, &names)
                .await?
                .into_iter()
                .map(|j| (j.field.clone(), j)) // clone: the map's key
                .collect();
        view.fields = source_fields(
            kind,
            &src,
            lang,
            cap,
            &rows,
            &jobs,
            self.translate.enabled,
            agent,
        );
        Ok(view)
    }

    /// `POST` a person's request to translate a wiki page or document: the
    /// jobs written or moved ahead (0: everything was already asked, the
    /// source is not indexed yet, or the instance does not translate).
    pub async fn request_source_translations(
        &self,
        proof: &Authorized<ProjectCtx>,
        target: &SourceRef,
        lang: Lang,
    ) -> Result<usize, ForgeError> {
        if proof.action() != Action::TranslationRequest {
            return Err(mismatch(proof.action()));
        }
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
        let project = *proof.id();
        let (kind, src) = load(&self.db, project, target).await?;
        let Some(src) = src else {
            return Ok(0);
        };
        let done = store_docs::request_source(
            &self.db,
            kind,
            project,
            &src,
            &[lang],
            user,
            MAX_REQUESTS_PER_MINUTE,
        )
        .await?;
        if done.limited && done.written == 0 {
            return Err(ForgeError::new(ErrorCode::RateLimited)
                .with_context("reason", "translation_requests")
                .with_context("retry_after_s", 60));
        }
        Ok(done.written)
    }
}
