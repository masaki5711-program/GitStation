//! A merge request's content translations (plan 23, ADR-0043).
//!
//! - `GET …/merge-requests/{iid}/translations?lang=ja|en|id`
//!   (`MergeRequestRead`, the merge request's loader): each field — title,
//!   description, notes — in the display language: `ready` (with the
//!   translation, its source language, model, prompt version and time),
//!   `pending`, `unavailable`, `same_language`, `skipped` or `withheld` (a
//!   confidential source read by an agent token, an act-as request or
//!   `Forge-Context-Audience: agent`: no body). Every translation carries
//!   the machine-translation label. Reading writes nothing.
//! - `POST …/merge-requests/{iid}/translations/requests` with
//!   `{"lang": "en"}` (`TranslationRequest`: a person who reads the merge
//!   request; agent tokens, service accounts, bots and act-as 403):
//!   enqueue references to the fields (idempotent), at most 30 new jobs a
//!   minute per person (429 `FG-WEB-0010`).
//!
//! The body is Markdown exactly as the source's: the screen renders it with
//! the same sanitized renderer (never raw HTML), and nothing in a
//! translation is acted on (mentions, references and closing keywords of a
//! translation notify or close nothing — only the source is parsed).

use axum::http::request::Parts;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use forge_auth::MergeRequestCtx;
use forge_core::llm::translate::Lang;
use forge_core::UserId;
use forge_review::translations::{FieldView, TranslationsView, MACHINE_LABEL};
use serde::{Deserialize, Serialize};

use super::loaders::MergeRequestRead;
use super::review;
use crate::app::AppState;
use crate::body::param_invalid;
use crate::registry::{BodyLoader, Dispatched, LoadFuture, Loader, QueryParam};
use crate::routes::write::{bounded, json, no_store};

/// The path after `{iid}` of [`TRANSLATIONS`].
pub const TRANSLATIONS_SUFFIX: &str = "/translations";
/// `GET` a merge request's translations into one language.
pub const TRANSLATIONS: &str = "/api/v1/projects/{id}/merge-requests/{iid}/translations";
/// `GET …/translations`: the merge request, loaded as for a read.
pub const TRANSLATIONS_OF: MergeRequestRead = MergeRequestRead(TRANSLATIONS_SUFFIX);
/// The path after `{iid}` of [`TRANSLATION_REQUESTS`].
pub const TRANSLATION_REQUESTS_SUFFIX: &str = "/translations/requests";
/// `POST` a person's request to translate a merge request.
pub const TRANSLATION_REQUESTS: &str =
    "/api/v1/projects/{id}/merge-requests/{iid}/translations/requests";
/// `POST …/translations/requests`: the merge request, loaded as for a read.
pub const TRANSLATION_REQUESTS_OF: MergeRequestRead = MergeRequestRead(TRANSLATION_REQUESTS_SUFFIX);
/// The query of [`TRANSLATIONS`] (`openapi.json`).
pub const TRANSLATIONS_QUERY: &[QueryParam] = &[QueryParam {
    name: "lang",
    description: "Required: the display language, ja, en or id",
    integer_range: None,
}];
/// The request's body is one small field.
pub const TRANSLATION_REQUEST_MAX_BODY: usize = 256;

/// One field.
#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct TranslationFieldBody {
    /// `title`, `description` or `note:<id>`.
    pub field: String,
    /// `ready`, `pending`, `unavailable`, `same_language`, `skipped` or
    /// `withheld`.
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

/// `GET …/merge-requests/{iid}/translations`.
#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct TranslationsBody {
    #[schema(minimum = 1)]
    pub iid: i64,
    /// The display language asked for.
    pub lang: String,
    /// Whether the instance translates (`llm.translate.enabled`).
    pub enabled: bool,
    /// "機械翻訳 (AI) / Machine translation (AI)": shown beside every
    /// translation.
    pub label: String,
    pub fields: Vec<TranslationFieldBody>,
}

/// `POST …/translations/requests`.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct TranslationRequest {
    /// `ja`, `en` or `id`.
    pub lang: String,
}

/// What a request did.
#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct TranslationRequestBody {
    #[schema(minimum = 1)]
    pub iid: i64,
    pub lang: String,
    /// Jobs written or moved ahead (0: everything was already asked, or
    /// the instance does not translate).
    #[schema(minimum = 0)]
    pub queued: i64,
}

fn lang_of(raw: &str) -> Result<Lang, forge_errors::ForgeError> {
    Lang::parse(raw).ok_or_else(|| param_invalid("lang", "ja_en_or_id"))
}

fn field_body(f: FieldView) -> TranslationFieldBody {
    TranslationFieldBody {
        field: f.field,
        state: f.state.as_str().to_owned(),
        source_lang: f.source_lang.map(|l| l.as_str().to_owned()),
        body: f.body,
        model: f.model,
        prompt_version: f.prompt_version,
        translated_at: f.translated_at,
    }
}

/// The body of a view (pure).
pub fn translations_body(view: TranslationsView) -> TranslationsBody {
    TranslationsBody {
        iid: view.iid,
        lang: view.lang.as_str().to_owned(),
        enabled: view.enabled,
        label: MACHINE_LABEL.to_owned(),
        fields: view.fields.into_iter().map(field_body).collect(),
    }
}

/// `GET …/merge-requests/{iid}/translations` → `200` (module docs).
pub async fn translations(state: AppState, request: Dispatched<MergeRequestCtx>) -> Response {
    let audience = crate::routes::context::audience(&request);
    let query = request.raw_query().map(str::to_owned);
    let w = request.into_write();
    let built = async {
        let declared_agent = audience?.is_agent();
        let params = crate::routes::browse::query(query.as_deref(), &["lang"])?;
        let lang = lang_of(
            crate::routes::browse::take(&params, "lang")
                .ok_or_else(|| param_invalid("lang", "required"))?,
        )?;
        let view = bounded(
            &state,
            "merge_request_translations",
            review(&state)?.translations(&w.proof, lang, declared_agent),
        )
        .await?;
        json(translations_body(view))
    }
    .await;
    match built {
        Ok(value) => no_store(StatusCode::OK, value),
        Err(e) => w.ctx.fail(e).into_response(),
    }
}

impl BodyLoader<AppState, TranslationRequest> for MergeRequestRead {
    type Ctx = MergeRequestCtx;
    fn load<'a>(
        &'a self,
        state: &'a AppState,
        parts: &'a Parts,
        _body: &'a TranslationRequest,
        viewer: Option<UserId>,
    ) -> LoadFuture<'a, MergeRequestCtx> {
        Loader::load(self, state, parts, viewer)
    }
}

/// `POST …/translations/requests` → `200` (module docs).
pub async fn request_translations(
    state: AppState,
    request: Dispatched<MergeRequestCtx, TranslationRequest>,
) -> Response {
    let w = request.into_write();
    let built = async {
        let lang = lang_of(&w.input.lang)?;
        let iid = w.proof.id().1.ok_or_else(|| {
            forge_errors::ForgeError::new(forge_errors::ErrorCode::Internal)
                .with_context("reason", "proof_without_iid")
        })?;
        let queued = bounded(
            &state,
            "merge_request_translation_request",
            review(&state)?.request_translations(&w.proof, lang),
        )
        .await?;
        json(TranslationRequestBody {
            iid,
            lang: lang.as_str().to_owned(),
            queued: i64::try_from(queued).unwrap_or(i64::MAX),
        })
    }
    .await;
    match built {
        Ok(value) => no_store(StatusCode::OK, value),
        Err(e) => w.ctx.fail(e).into_response(),
    }
}
