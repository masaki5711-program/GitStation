//! The machine translation of wiki pages and plan 13 documents (plan 23
//! phase 2, ADR-0043 Amendment 2026-12-18; `forge_review::translations::
//! docs`).
//!
//! | Route | Action | Answer |
//! |---|---|---|
//! | `GET …/wiki/translations?path=&lang=` | `RepoBrowse` on the wiki project | the page's translation |
//! | `POST …/wiki/translations/requests` `{"lang", "path"}` | `TranslationRequest` | jobs queued |
//! | `GET …/documents/{doc_id}/machine-translation?lang=` | `RepoBrowse` | the document's sections' translations |
//! | `POST …/documents/{doc_id}/machine-translation` `{"lang"}` | `TranslationRequest` | jobs queued |
//!
//! (`…` is `/api/v1/projects/{id}`.) The registry authenticates, the
//! loader reads the project and `authorize()` decides; reading writes
//! nothing. The existing `GET …/documents/{doc_id}?lang=` stays a person's
//! translation (`<id>.<lang>.md`), which wins over a machine one
//! (`human: true`). Only the default branch's tip is translated (`commit`:
//! the screen compares it with the revision it shows). A translation is
//! Markdown like the source, rendered by the same sanitizer, never acted
//! on; every one carries the machine-translation label.

use axum::http::request::Parts;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use forge_auth::ProjectCtx;
use forge_core::llm::translate::Lang;
use forge_core::UserId;
use forge_errors::ForgeError;
use forge_review::translations::docs::{SourceField, SourceRef, SourceView};
use forge_review::translations::MACHINE_LABEL;
use serde::{Deserialize, Serialize};

use crate::app::AppState;
use crate::body::param_invalid;
use crate::registry::{BodyLoader, Dispatched, LoadFuture, Loader, QueryParam};
use crate::routes::browse::{query, take, RepositoryOf};
use crate::routes::documents::{ref_id, DocumentOf};
use crate::routes::merge_requests::TranslationRequest;
use crate::routes::write::{bounded, json, no_store};

/// `GET` a wiki page's machine translation.
pub const WIKI: &str = "/api/v1/projects/{id}/wiki/translations";
/// `GET …/wiki/translations`: the wiki project, loaded as for a browse.
pub const WIKI_OF: RepositoryOf = RepositoryOf("/wiki/translations");
/// `POST` a person's request to translate a wiki page.
pub const WIKI_REQUESTS: &str = "/api/v1/projects/{id}/wiki/translations/requests";
/// `POST …/wiki/translations/requests`: the wiki project.
pub const WIKI_REQUESTS_OF: RepositoryOf = RepositoryOf("/wiki/translations/requests");
/// `GET` / `POST` a document's machine translation.
pub const DOCUMENT: &str = "/api/v1/projects/{id}/documents/{doc_id}/machine-translation";
const DOCUMENT_SUFFIX: &str = "/machine-translation";
/// The request bodies are small.
pub const MAX_BODY: usize = 2_048;
/// The longest page path asked for (the job's field carries it).
use forge_review::translations::docs::MAX_PATH_CHARS;

const LANG_PARAM: QueryParam = QueryParam {
    name: "lang",
    description: "Required: the display language, ja, en or id",
    integer_range: None,
};

/// The query of [`WIKI`].
pub const WIKI_QUERY: &[QueryParam] = &[
    QueryParam {
        name: "path",
        description: "Required: the page's file path in the wiki (e.g. WIKI-0001.md)",
        integer_range: None,
    },
    LANG_PARAM,
];
/// The query of [`DOCUMENT`] (`GET`).
pub const DOCUMENT_QUERY: &[QueryParam] = &[LANG_PARAM];

/// One field: a wiki page, or one section of a document.
#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SourceTranslationFieldBody {
    /// `page:<path>` or `doc:<id>#<n>`.
    pub field: String,
    /// The section's level-2 heading as written (`null`: the text before
    /// the first heading, or a wiki page).
    #[schema(required = true)]
    pub heading: Option<String>,
    /// `ready`, `pending`, `unavailable`, `same_language`, `skipped`,
    /// `withheld` or `too_large`.
    pub state: String,
    /// `ja`, `en` or `id` (`null`: not known).
    #[schema(required = true)]
    pub source_lang: Option<String>,
    /// The translation, Markdown like the source (`ready` only). Render
    /// with the same sanitizer as the source; never as HTML.
    #[schema(required = true)]
    pub body: Option<String>,
    /// `name:tag` of the model (`ready` and `withheld`).
    #[schema(required = true)]
    pub model: Option<String>,
    #[schema(required = true)]
    pub prompt_version: Option<i32>,
    /// UTC.
    #[schema(required = true)]
    pub translated_at: Option<String>,
}

/// A wiki page's or document's machine translation.
#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SourceTranslationsBody {
    /// The display language asked for.
    pub lang: String,
    /// Whether the instance translates (`llm.translate.enabled`).
    pub enabled: bool,
    /// "機械翻訳 (AI) / Machine translation (AI)": shown beside every
    /// translation.
    pub label: String,
    /// The source's path at the default branch's tip (`null`: not indexed
    /// yet — nothing to show).
    #[schema(required = true)]
    pub path: Option<String>,
    /// The default-branch commit the translations are of (`null`: none
    /// indexed yet). A screen showing another revision shows the original.
    #[schema(required = true)]
    pub commit: Option<String>,
    /// A person translated it into `lang` (`<id>.<lang>.md`): read that
    /// translation (`GET …/documents/{doc_id}?lang=`); no fields.
    pub human: bool,
    pub fields: Vec<SourceTranslationFieldBody>,
}

/// `POST …/wiki/translations/requests`.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct WikiTranslationRequest {
    /// `ja`, `en` or `id`.
    pub lang: String,
    /// The page's file path in the wiki.
    pub path: String,
}

/// What a request did.
#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SourceTranslationRequestBody {
    pub lang: String,
    /// Jobs written or moved ahead (0: everything was already asked, the
    /// source is not indexed yet, or the instance does not translate).
    #[schema(minimum = 0)]
    pub queued: i64,
}

fn lang_of(raw: &str) -> Result<Lang, ForgeError> {
    Lang::parse(raw).ok_or_else(|| param_invalid("lang", "ja_en_or_id"))
}

/// A wiki page's path (a key of the index, never a file system path).
fn page_path(raw: &str) -> Result<String, ForgeError> {
    let ok = !raw.is_empty()
        && raw.chars().count() <= MAX_PATH_CHARS
        && raw.ends_with(".md")
        && !raw.starts_with('/')
        && !raw.chars().any(char::is_control);
    if ok {
        Ok(raw.to_owned())
    } else {
        Err(param_invalid("path", "invalid"))
    }
}

/// The document id of [`DOCUMENT`]'s path.
fn doc_id_of(raw_path: &str) -> Result<String, ForgeError> {
    let id = raw_path
        .split_once("/documents/")
        .map(|(_, rest)| rest)
        .and_then(|rest| rest.strip_suffix(DOCUMENT_SUFFIX))
        .ok_or_else(|| param_invalid("doc_id", "invalid"))?;
    ref_id("doc_id", id)
}

fn field_body(f: SourceField) -> SourceTranslationFieldBody {
    SourceTranslationFieldBody {
        field: f.view.field,
        heading: f.heading,
        state: f.view.state.as_str().to_owned(),
        source_lang: f.view.source_lang.map(|l| l.as_str().to_owned()),
        body: f.view.body,
        model: f.view.model,
        prompt_version: f.view.prompt_version,
        translated_at: f.view.translated_at,
    }
}

/// The body of a view (pure).
pub fn source_translations_body(view: SourceView) -> SourceTranslationsBody {
    SourceTranslationsBody {
        lang: view.lang.as_str().to_owned(),
        enabled: view.enabled,
        label: MACHINE_LABEL.to_owned(),
        path: view.path,
        commit: view.commit,
        human: view.human,
        fields: view.fields.into_iter().map(field_body).collect(),
    }
}

fn review(state: &AppState) -> Result<&forge_review::Review, ForgeError> {
    state.review.as_deref().ok_or_else(|| {
        ForgeError::new(forge_errors::ErrorCode::Internal)
            .with_context("reason", "review_unconfigured")
    })
}

/// `GET` the translation of `target` read with `params` (`lang` and, for
/// a wiki page, `path`).
async fn read(
    state: AppState,
    request: Dispatched<ProjectCtx>,
    route: &'static str,
    wiki: bool,
) -> Response {
    let audience = crate::routes::context::audience(&request);
    let raw_query = request.raw_query().map(str::to_owned);
    let raw_path = request.raw_path().to_owned();
    let w = request.into_write();
    let built = async {
        let declared_agent = audience?.is_agent();
        let names: &[&'static str] = if wiki { &["path", "lang"] } else { &["lang"] };
        let params = query(raw_query.as_deref(), names)?;
        let lang =
            lang_of(take(&params, "lang").ok_or_else(|| param_invalid("lang", "required"))?)?;
        let target = if wiki {
            SourceRef::WikiPage {
                path: page_path(
                    take(&params, "path").ok_or_else(|| param_invalid("path", "required"))?,
                )?,
            }
        } else {
            SourceRef::Document {
                id: doc_id_of(&raw_path)?,
            }
        };
        let view = bounded(
            &state,
            route,
            review(&state)?.source_translations(&w.proof, &target, lang, declared_agent),
        )
        .await?;
        json(source_translations_body(view))
    }
    .await;
    match built {
        Ok(value) => no_store(StatusCode::OK, value),
        Err(e) => w.ctx.fail(e).into_response(),
    }
}

/// `GET …/wiki/translations` → `200` (module docs).
pub async fn wiki_translations(state: AppState, request: Dispatched<ProjectCtx>) -> Response {
    read(state, request, "wiki_translations", true).await
}

/// `GET …/documents/{doc_id}/machine-translation` → `200` (module docs).
pub async fn document_translations(state: AppState, request: Dispatched<ProjectCtx>) -> Response {
    read(state, request, "document_translations", false).await
}

async fn ask(
    state: &AppState,
    w: &crate::registry::WriteParts<ProjectCtx, impl Sized>,
    route: &'static str,
    target: SourceRef,
    lang: Lang,
) -> Result<serde_json::Value, ForgeError> {
    let queued = bounded(
        state,
        route,
        review(state)?.request_source_translations(&w.proof, &target, lang),
    )
    .await?;
    json(SourceTranslationRequestBody {
        lang: lang.as_str().to_owned(),
        queued: i64::try_from(queued).unwrap_or(i64::MAX),
    })
}

/// `POST …/wiki/translations/requests` → `200` (module docs).
pub async fn request_wiki_translations(
    state: AppState,
    request: Dispatched<ProjectCtx, WikiTranslationRequest>,
) -> Response {
    let w = request.into_write();
    let built = async {
        let lang = lang_of(&w.input.lang)?;
        let path = page_path(&w.input.path)?;
        ask(
            &state,
            &w,
            "wiki_translation_request",
            SourceRef::WikiPage { path },
            lang,
        )
        .await
    }
    .await;
    match built {
        Ok(value) => no_store(StatusCode::OK, value),
        Err(e) => w.ctx.fail(e).into_response(),
    }
}

/// `POST …/documents/{doc_id}/machine-translation` → `200` (module docs).
pub async fn request_document_translations(
    state: AppState,
    request: Dispatched<ProjectCtx, TranslationRequest>,
) -> Response {
    let raw_path = request.raw_path().to_owned();
    let w = request.into_write();
    let built = async {
        let lang = lang_of(&w.input.lang)?;
        let id = doc_id_of(&raw_path)?;
        ask(
            &state,
            &w,
            "document_translation_request",
            SourceRef::Document { id },
            lang,
        )
        .await
    }
    .await;
    match built {
        Ok(value) => no_store(StatusCode::OK, value),
        Err(e) => w.ctx.fail(e).into_response(),
    }
}

impl BodyLoader<AppState, WikiTranslationRequest> for RepositoryOf {
    type Ctx = ProjectCtx;
    fn load<'a>(
        &'a self,
        state: &'a AppState,
        parts: &'a Parts,
        _body: &'a WikiTranslationRequest,
        viewer: Option<UserId>,
    ) -> LoadFuture<'a, ProjectCtx> {
        Loader::load(self, state, parts, viewer)
    }
}

impl BodyLoader<AppState, TranslationRequest> for DocumentOf {
    type Ctx = ProjectCtx;
    fn load<'a>(
        &'a self,
        state: &'a AppState,
        parts: &'a Parts,
        _body: &'a TranslationRequest,
        viewer: Option<UserId>,
    ) -> LoadFuture<'a, ProjectCtx> {
        Loader::load(self, state, parts, viewer)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::panic, clippy::expect_used)] // tests may fail loudly

    use super::{doc_id_of, page_path};

    #[test]
    fn paths_and_ids_are_checked() {
        assert_eq!(
            doc_id_of("/api/v1/projects/3/documents/SPEC-0001/machine-translation").expect("id"),
            "SPEC-0001"
        );
        assert!(doc_id_of("/api/v1/projects/3/documents/a/b/machine-translation").is_err());
        assert!(page_path("pages/WIKI-0001.md").is_ok());
        for bad in ["", "/etc/passwd.md", "WIKI-0001.txt", "a\nb.md"] {
            assert!(page_path(bad).is_err(), "{bad:?}");
        }
    }
}
