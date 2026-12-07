//! The builder without a project and a person's agent models (plan 16
//! §10.2, §11.3 P2, ADR-0032 Amendment 2026-12-07 P2;
//! `forge_marketplace::models`).
//!
//! A *source* is `{"base": "slug@version", "overrides"?: {slot:
//! require|null}, "additions"?: [require]}` or `{"selection": [{"slug",
//! "version"}]}`; it is resolved to a pinned selection and compiled for no
//! project (the lock names none) with the project builder's verification.
//!
//! - `POST /api/v1/agent-builder/preview` (`AgentBuilderPreview`: every
//!   signed-in account, `read_api`): the pinned selection, the lock and
//!   the files. Writes nothing.
//! - `POST /api/v1/agent-builder/export.zip`: the same build as the
//!   deterministic ZIP (`application/zip`; the same bytes for the same
//!   versions).
//! - `GET /api/v1/user/agent-models` (`AgentModelList`): the caller's own
//!   models, archived ones included.
//! - `POST /api/v1/user/agent-models` `{name, source}` (`AgentModelSave` on
//!   the instance: a person in a web session): a new model and its version
//!   1 (`201`).
//! - `GET …/agent-models/{id}` / `…/versions` / `…/versions/{v}`
//!   (`AgentModelRead`: the owner only — anyone else 404, administrators
//!   included; a token of the owner too, for `gstn agent install`).
//! - `POST …/agent-models/{id}/versions` `{expected_version, source}`
//!   (`AgentModelSave`): the next version when the newest is still
//!   `expected_version` (`409 FG-AGENT-0023` otherwise) — `201`.
//! - `POST …/agent-models/{id}/archive` (`AgentModelArchive`): archived
//!   (hidden from new saves, still readable).
//! - `GET …/versions/{v}/export.zip` (`AgentModelExport`): the saved
//!   version's ZIP.
//! - `POST …/versions/{v}/apply` `{project_id, title?}` (`AgentModelApply`
//!   on the project — the builder's merge request, a Developer, a person —
//!   and `AgentModelRead` on the model, decided in the route): the project
//!   builder's commit and merge request of the saved selection (`201`).
//!
//! Limits per caller (`429 FG-WEB-0010`): 60 builds a minute (preview and
//! every ZIP), 60 saves an hour (create, new version, archive), 10 applies
//! an hour.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::header;
use axum::http::request::Parts;
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use forge_auth::{prove, Action, AgentModelCtx, InstanceCtx, ProjectCtx};
use forge_core::{parse_positive_id, ProjectId, UserId};
use forge_errors::{ErrorCode, ForgeError};
use forge_marketplace::models::stored_selection;
use forge_marketplace::{ModelBuild, ModelSource, StoredModel, StoredModelVersion};
use serde::{Deserialize, Serialize};

use crate::app::AppState;
use crate::body::param_invalid;
use crate::registry::{BodyLoader, Dispatched, LoadFuture, Loader, Lookup};
use crate::routes::agent_builder::{compile_with, BuildPartBody};
use crate::routes::agent_parts::{found, marketplace, request_of, respond};
use crate::routes::browse::load_project_lookup;
use crate::routes::namespaces::CallerLimiter;
use crate::routes::write::{absent, bounded, json, no_store};

/// `POST` the builder's Dry-Run without a project.
pub const PREVIEW: &str = "/api/v1/agent-builder/preview";
/// `POST` the same build as a ZIP.
pub const EXPORT: &str = "/api/v1/agent-builder/export.zip";
/// `GET` the caller's models, `POST` a new one.
pub const MODELS: &str = "/api/v1/user/agent-models";
/// `GET` one model.
pub const MODEL: &str = "/api/v1/user/agent-models/{id}";
/// `GET` its versions, `POST` the next one.
pub const VERSIONS: &str = "/api/v1/user/agent-models/{id}/versions";
/// `GET` one version.
pub const VERSION: &str = "/api/v1/user/agent-models/{id}/versions/{version}";
/// `GET` a version's ZIP.
pub const VERSION_EXPORT: &str = "/api/v1/user/agent-models/{id}/versions/{version}/export.zip";
/// `POST` a version's merge request in a project.
pub const APPLY: &str = "/api/v1/user/agent-models/{id}/versions/{version}/apply";
/// `POST` archive a model.
pub const ARCHIVE: &str = "/api/v1/user/agent-models/{id}/archive";
const PREFIX: &str = "/api/v1/user/agent-models/";
/// A source of at most 200 parts and 32 slots.
pub const MAX_BODY: usize = 64 * 1024;

/// Builds (preview and every ZIP) per caller per minute.
pub const BUILD_LIMIT: u32 = 60;
pub const BUILD_WINDOW: Duration = Duration::from_secs(60);
/// Saves (create, new version, archive) per caller per hour.
pub const SAVE_LIMIT: u32 = 60;
pub const SAVE_WINDOW: Duration = Duration::from_secs(3600);
/// Applies per caller per hour.
pub const APPLY_LIMIT: u32 = 10;
pub const APPLY_WINDOW: Duration = Duration::from_secs(3600);

/// The builds' per-caller limiter.
pub fn build_limiter() -> CallerLimiter {
    CallerLimiter::new("agent_model_build", BUILD_LIMIT, BUILD_WINDOW)
}

/// The saves' per-caller limiter.
pub fn save_limiter() -> CallerLimiter {
    CallerLimiter::new("agent_model_save", SAVE_LIMIT, SAVE_WINDOW)
}

/// The applies' per-caller limiter.
pub fn apply_limiter() -> CallerLimiter {
    CallerLimiter::new("agent_model_apply", APPLY_LIMIT, APPLY_WINDOW)
}

/// One pinned part of a source.
#[derive(Debug, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PinnedPartItem {
    pub slug: String,
    /// The exact published version (`1.2.3`).
    pub version: String,
}

/// The builder's input: a base with slot choices, or a pinned selection
/// (exactly one of `base` and `selection`).
#[derive(Debug, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ModelSourceBody {
    /// `slug@version` of a published base.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    /// Slot name → `slug` or `slug@range` (null: leave an optional slot
    /// empty).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overrides: Option<BTreeMap<String, Option<String>>>,
    /// Parts added beyond the base (`slug` or `slug@range`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub additions: Option<Vec<String>>,
    /// The exact versions, without a base.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection: Option<Vec<PinnedPartItem>>,
}

impl ModelSourceBody {
    fn value(&self) -> Result<serde_json::Value, ForgeError> {
        json(self)
    }
}

/// `POST /api/v1/agent-builder/preview` and `…/export.zip`.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ModelPreviewRequest {
    pub source: ModelSourceBody,
}

/// `POST /api/v1/user/agent-models`.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ModelCreateRequest {
    /// 1..=100 characters, no control character.
    pub name: String,
    pub source: ModelSourceBody,
}

/// `POST …/agent-models/{id}/versions`.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ModelSaveRequest {
    /// The newest version the caller saw (the compare-and-swap).
    #[schema(minimum = 1)]
    pub expected_version: i32,
    pub source: ModelSourceBody,
}

/// `POST …/versions/{v}/apply`.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ModelApplyRequest {
    #[schema(minimum = 1)]
    pub project_id: i64,
    /// The merge request's title (1..=255 characters).
    #[serde(default)]
    pub title: Option<String>,
}

/// One pinned part of a build.
#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PinnedSelectionBody {
    pub slug: String,
    pub version: String,
    /// `base` (the base's default), `user` (a slot choice or an addition).
    pub selected_by: String,
    #[schema(required = true)]
    pub reason: Option<String>,
}

/// One file of a build.
#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ModelFileBody {
    pub path: String,
    #[schema(minimum = 0)]
    pub bytes: u64,
}

/// The builder's preview without a project.
#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ModelPreviewBody {
    /// `sha256:<hex>` of the lock.
    pub lock_digest: String,
    /// `.gitstation/agent.lock.json` (no project named).
    pub lock: String,
    pub selection: Vec<PinnedSelectionBody>,
    pub parts: Vec<BuildPartBody>,
    /// Every file, the lock included, by path.
    pub files: Vec<ModelFileBody>,
}

/// One model.
#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AgentModelBody {
    #[schema(minimum = 1)]
    pub id: i64,
    pub name: String,
    /// UTC, RFC 3339.
    pub created_at: String,
    #[schema(required = true)]
    pub archived_at: Option<String>,
    #[schema(minimum = 1)]
    pub latest_version: i32,
    #[schema(required = true)]
    pub latest_lock_digest: Option<String>,
    #[schema(required = true)]
    pub latest_saved_at: Option<String>,
}

/// The caller's models, newest first (at most 500).
#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AgentModelListBody {
    pub models: Vec<AgentModelBody>,
}

/// One saved version.
#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AgentModelVersionBody {
    #[schema(minimum = 1)]
    pub model_id: i64,
    #[schema(minimum = 1)]
    pub version: i32,
    /// The builder's input as saved.
    #[schema(value_type = Object)]
    pub source: serde_json::Value,
    /// `[{"slug","version","selected_by","reason"}]`.
    #[schema(value_type = Object)]
    pub selection: serde_json::Value,
    pub lock_digest: String,
    /// UTC, RFC 3339.
    pub created_at: String,
}

/// A model's versions, newest first (at most 1000).
#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AgentModelVersionListBody {
    pub versions: Vec<AgentModelVersionBody>,
}

/// What was saved.
#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AgentModelSavedBody {
    #[schema(minimum = 1)]
    pub model_id: i64,
    #[schema(minimum = 1)]
    pub version: i32,
    pub lock_digest: String,
}

/// The archive.
#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AgentModelArchivedBody {
    #[schema(minimum = 1)]
    pub model_id: i64,
    /// False when it was archived already (nothing changed).
    pub archived_now: bool,
}

fn model_body(m: StoredModel) -> AgentModelBody {
    AgentModelBody {
        id: m.id,
        name: m.name,
        created_at: m.created_at,
        archived_at: m.archived_at,
        latest_version: m.latest_version,
        latest_lock_digest: m.latest_lock_digest,
        latest_saved_at: m.latest_saved_at,
    }
}

fn version_body(v: StoredModelVersion) -> AgentModelVersionBody {
    AgentModelVersionBody {
        model_id: v.model_id,
        version: v.version,
        source: v.source,
        selection: v.selection,
        lock_digest: v.lock_digest,
        created_at: v.created_at,
    }
}

fn preview_body(b: &ModelBuild) -> ModelPreviewBody {
    ModelPreviewBody {
        lock_digest: b.compiled.lock_digest.clone(), // clone: the answer owns it
        lock: String::from_utf8_lossy(&b.compiled.lock).into_owned(),
        selection: b
            .selection
            .iter()
            .map(|s| PinnedSelectionBody {
                slug: s.slug.clone(),               // clone: as above
                version: s.version.clone(),         // clone: as above
                selected_by: s.selected_by.clone(), // clone: as above
                reason: s.reason.clone(),           // clone: as above
            })
            .collect(),
        parts: b
            .parts
            .iter()
            .map(|p| BuildPartBody {
                slug: p.slug.clone(),                 // clone: as above
                kind: p.kind.clone(),                 // clone: as above
                version: p.version.clone(),           // clone: as above
                channel: p.channel.clone(),           // clone: as above
                capabilities: p.capabilities.clone(), // clone: as above
            })
            .collect(),
        files: b
            .compiled
            .written()
            .iter()
            .map(|(path, bytes)| ModelFileBody {
                path: path.clone(), // clone: as above
                bytes: bytes.len() as u64,
            })
            .collect(),
    }
}

/// The ZIP as a download (never cached, never sniffed).
fn zip_response(bytes: Vec<u8>, lock_digest: &str) -> Response {
    let short: String = lock_digest
        .strip_prefix("sha256:")
        .unwrap_or(lock_digest)
        .chars()
        .take(12)
        .collect();
    let len = bytes.len();
    let mut res = Body::from(bytes).into_response();
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/zip"),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    if let Ok(v) = HeaderValue::from_str(&format!(
        "attachment; filename=\"agent-config-{short}.zip\""
    )) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    if let Ok(v) = HeaderValue::from_str(&len.to_string()) {
        h.insert(header::CONTENT_LENGTH, v);
    }
    if let Ok(v) = HeaderValue::from_str(lock_digest) {
        h.insert("x-forge-lock-digest", v);
    }
    res
}

fn caller(user: Option<UserId>) -> Result<UserId, ForgeError> {
    user.ok_or_else(|| {
        ForgeError::new(ErrorCode::Internal).with_context("reason", "proof_without_user")
    })
}

fn charge(limiter: &CallerLimiter, user: UserId) -> Result<(), ForgeError> {
    limiter
        .check(user, Instant::now())
        .map_err(|retry| limiter.refused(retry))
}

/// What a model path names: the model and, below `versions/`, a version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ModelPath {
    model: i64,
    version: Option<i32>,
}

/// `…/agent-models/{id}[/versions[/{v}[/export.zip|/apply]]|/archive]`.
fn model_path(raw: &str) -> Result<ModelPath, ForgeError> {
    let segments: Vec<&str> = raw
        .strip_prefix(PREFIX)
        .map(|rest| rest.split('/').collect())
        .unwrap_or_default();
    let id =
        |s: &str| parse_positive_id(s).ok_or_else(|| param_invalid("id", "not_positive_decimal"));
    let version = |s: &str| {
        parse_positive_id(s)
            .and_then(|v| i32::try_from(v).ok())
            .ok_or_else(|| param_invalid("version", "not_positive_decimal"))
    };
    match segments.as_slice() {
        [m] | [m, "versions"] | [m, "archive"] => Ok(ModelPath {
            model: id(m)?,
            version: None,
        }),
        [m, "versions", v] | [m, "versions", v, "export.zip" | "apply"] => Ok(ModelPath {
            model: id(m)?,
            version: Some(version(v)?),
        }),
        _ => Err(param_invalid("id", "not_positive_decimal")),
    }
}

/// Decided on the instance (preview, export, list, create).
pub struct OnInstance;

impl Loader<AppState> for OnInstance {
    type Ctx = InstanceCtx;
    fn load<'a>(
        &'a self,
        _: &'a AppState,
        _: &'a Parts,
        _: Option<UserId>,
    ) -> LoadFuture<'a, InstanceCtx> {
        Box::pin(async { Ok(found(InstanceCtx)) })
    }
}

impl BodyLoader<AppState, ModelPreviewRequest> for OnInstance {
    type Ctx = InstanceCtx;
    fn load<'a>(
        &'a self,
        _: &'a AppState,
        _: &'a Parts,
        _: &'a ModelPreviewRequest,
        _: Option<UserId>,
    ) -> LoadFuture<'a, InstanceCtx> {
        Box::pin(async { Ok(found(InstanceCtx)) })
    }
}

impl BodyLoader<AppState, ModelCreateRequest> for OnInstance {
    type Ctx = InstanceCtx;
    fn load<'a>(
        &'a self,
        _: &'a AppState,
        _: &'a Parts,
        _: &'a ModelCreateRequest,
        _: Option<UserId>,
    ) -> LoadFuture<'a, InstanceCtx> {
        Box::pin(async { Ok(found(InstanceCtx)) })
    }
}

/// Decided on the model of the path (its owner).
pub struct ModelOf;

async fn model_lookup(
    state: &AppState,
    parts: &Parts,
) -> Result<Lookup<AgentModelCtx>, ForgeError> {
    let path = model_path(parts.uri.path())?;
    let loaded = bounded(
        state,
        "agent_model_load",
        marketplace(state)?.load_model(path.model),
    )
    .await?;
    Ok(match loaded {
        Some((ctx, _)) => found(ctx),
        None => absent::<AgentModelCtx>(),
    })
}

impl Loader<AppState> for ModelOf {
    type Ctx = AgentModelCtx;
    fn load<'a>(
        &'a self,
        state: &'a AppState,
        parts: &'a Parts,
        _: Option<UserId>,
    ) -> LoadFuture<'a, AgentModelCtx> {
        Box::pin(model_lookup(state, parts))
    }
}

impl BodyLoader<AppState, ModelSaveRequest> for ModelOf {
    type Ctx = AgentModelCtx;
    fn load<'a>(
        &'a self,
        state: &'a AppState,
        parts: &'a Parts,
        _: &'a ModelSaveRequest,
        _: Option<UserId>,
    ) -> LoadFuture<'a, AgentModelCtx> {
        Box::pin(model_lookup(state, parts))
    }
}

/// `…/apply`: decided on the body's project (the model is decided in the
/// handler).
pub struct ApplyOf;

impl BodyLoader<AppState, ModelApplyRequest> for ApplyOf {
    type Ctx = ProjectCtx;
    fn load<'a>(
        &'a self,
        state: &'a AppState,
        parts: &'a Parts,
        input: &'a ModelApplyRequest,
        viewer: Option<UserId>,
    ) -> LoadFuture<'a, ProjectCtx> {
        Box::pin(async move {
            model_path(parts.uri.path())?;
            if input.project_id < 1 {
                return Err(param_invalid("project_id", "not_positive"));
            }
            load_project_lookup(state, ProjectId::new(input.project_id), viewer).await
        })
    }
}

/// Resolve and build a source, charged to the caller's build limit.
async fn build_source(
    state: &AppState,
    user: UserId,
    source: &ModelSourceBody,
) -> Result<ModelBuild, ForgeError> {
    charge(&state.agent_model_build_limiter, user)?;
    let source = ModelSource::parse(&source.value()?)?;
    marketplace(state)?.preview_model(&source).await
}

/// `POST /api/v1/agent-builder/preview` → `200`.
pub async fn preview(
    state: AppState,
    request: Dispatched<InstanceCtx, ModelPreviewRequest>,
) -> Response {
    let w = request.into_write();
    let built = async {
        let user = caller(w.proof.principal().user())?;
        let b = build_source(&state, user, &w.input.source).await?;
        json(preview_body(&b))
    }
    .await;
    respond(&w.ctx, StatusCode::OK, built)
}

/// `POST /api/v1/agent-builder/export.zip` → `200 application/zip`.
pub async fn export(
    state: AppState,
    request: Dispatched<InstanceCtx, ModelPreviewRequest>,
) -> Response {
    let w = request.into_write();
    let built = async {
        let user = caller(w.proof.principal().user())?;
        let b = build_source(&state, user, &w.input.source).await?;
        Ok::<_, ForgeError>((b.zip()?, b.compiled.lock_digest))
    }
    .await;
    match built {
        Ok((bytes, digest)) => zip_response(bytes, &digest),
        Err(e) => w.ctx.fail(e).into_response(),
    }
}

/// `GET /api/v1/user/agent-models` → `200` the caller's models.
pub async fn list(state: AppState, request: Dispatched<InstanceCtx>) -> Response {
    let w = request.into_write();
    let built = async {
        let user = caller(w.proof.principal().user())?;
        let models = bounded(
            &state,
            "agent_model_list",
            marketplace(&state)?.models(user, true),
        )
        .await?;
        json(AgentModelListBody {
            models: models.into_iter().map(model_body).collect(),
        })
    }
    .await;
    respond(&w.ctx, StatusCode::OK, built)
}

/// `POST /api/v1/user/agent-models` → `201`.
pub async fn create(
    state: AppState,
    request: Dispatched<InstanceCtx, ModelCreateRequest>,
) -> Response {
    let w = request.into_write();
    let built = async {
        let user = caller(w.proof.principal().user())?;
        if !forge_marketplace::models::valid_model_name(&w.input.name) {
            return Err(param_invalid("name", "invalid"));
        }
        charge(&state.agent_model_save_limiter, user)?;
        let saved = marketplace(&state)?
            .create_model(
                &request_of(&w),
                &w.proof,
                &w.input.name,
                &w.input.source.value()?,
            )
            .await?;
        json(AgentModelSavedBody {
            model_id: saved.model_id,
            version: saved.version,
            lock_digest: saved.lock_digest,
        })
    }
    .await;
    respond(&w.ctx, StatusCode::CREATED, built)
}

fn not_found() -> ForgeError {
    ForgeError::new(ErrorCode::NotFound).with_context("resource", "agent_model_version")
}

/// `GET …/agent-models/{id}` → `200`.
pub async fn read(state: AppState, request: Dispatched<AgentModelCtx>) -> Response {
    let w = request.into_write();
    let built = async {
        let loaded = bounded(
            &state,
            "agent_model_read",
            marketplace(&state)?.load_model(*w.proof.id()),
        )
        .await?;
        let (_, model) = loaded.ok_or_else(not_found)?;
        json(model_body(model))
    }
    .await;
    respond(&w.ctx, StatusCode::OK, built)
}

/// `GET …/agent-models/{id}/versions` → `200`.
pub async fn versions(state: AppState, request: Dispatched<AgentModelCtx>) -> Response {
    let w = request.into_write();
    let built = async {
        let versions = bounded(
            &state,
            "agent_model_versions",
            marketplace(&state)?.model_versions(*w.proof.id()),
        )
        .await?;
        json(AgentModelVersionListBody {
            versions: versions.into_iter().map(version_body).collect(),
        })
    }
    .await;
    respond(&w.ctx, StatusCode::OK, built)
}

async fn stored_version(
    state: &AppState,
    model: i64,
    raw_path: &str,
) -> Result<StoredModelVersion, ForgeError> {
    let version = model_path(raw_path)?
        .version
        .ok_or_else(|| param_invalid("version", "not_positive_decimal"))?;
    bounded(
        state,
        "agent_model_version",
        marketplace(state)?.model_version(model, version),
    )
    .await?
    .ok_or_else(not_found)
}

/// `GET …/versions/{v}` → `200`.
pub async fn version(state: AppState, request: Dispatched<AgentModelCtx>) -> Response {
    let path = request.raw_path().to_owned();
    let w = request.into_write();
    let built = async {
        let v = stored_version(&state, *w.proof.id(), &path).await?;
        json(version_body(v))
    }
    .await;
    respond(&w.ctx, StatusCode::OK, built)
}

/// `GET …/versions/{v}/export.zip` → `200 application/zip`.
pub async fn version_export(state: AppState, request: Dispatched<AgentModelCtx>) -> Response {
    let path = request.raw_path().to_owned();
    let w = request.into_write();
    let built = async {
        let user = caller(w.proof.principal().user())?;
        let v = stored_version(&state, *w.proof.id(), &path).await?;
        charge(&state.agent_model_build_limiter, user)?;
        let b = marketplace(&state)?
            .build_model(&stored_selection(&v.selection)?)
            .await?;
        Ok::<_, ForgeError>((b.zip()?, b.compiled.lock_digest))
    }
    .await;
    match built {
        Ok((bytes, digest)) => zip_response(bytes, &digest),
        Err(e) => w.ctx.fail(e).into_response(),
    }
}

/// `POST …/agent-models/{id}/versions` → `201` the next version.
pub async fn save(
    state: AppState,
    request: Dispatched<AgentModelCtx, ModelSaveRequest>,
) -> Response {
    let w = request.into_write();
    let built = async {
        let user = caller(w.proof.principal().user())?;
        if w.input.expected_version < 1 {
            return Err(param_invalid("expected_version", "not_positive"));
        }
        charge(&state.agent_model_save_limiter, user)?;
        let saved = marketplace(&state)?
            .save_model_version(
                &request_of(&w),
                &w.proof,
                w.input.expected_version,
                &w.input.source.value()?,
            )
            .await?;
        json(AgentModelSavedBody {
            model_id: saved.model_id,
            version: saved.version,
            lock_digest: saved.lock_digest,
        })
    }
    .await;
    respond(&w.ctx, StatusCode::CREATED, built)
}

/// `POST …/agent-models/{id}/archive` → `200`.
pub async fn archive(state: AppState, request: Dispatched<AgentModelCtx>) -> Response {
    let w = request.into_write();
    let built = async {
        let user = caller(w.proof.principal().user())?;
        charge(&state.agent_model_save_limiter, user)?;
        let now = bounded(
            &state,
            "agent_model_archive",
            marketplace(&state)?.archive_model(&request_of(&w), &w.proof),
        )
        .await?;
        json(AgentModelArchivedBody {
            model_id: *w.proof.id(),
            archived_now: now,
        })
    }
    .await;
    respond(&w.ctx, StatusCode::OK, built)
}

/// `POST …/versions/{v}/apply` → `201` the builder's commit and merge
/// request (decided `AgentModelApply` on the project by the dispatcher,
/// `AgentModelRead` on the model here).
pub async fn apply(
    state: AppState,
    request: Dispatched<ProjectCtx, ModelApplyRequest>,
) -> Response {
    let ctx = request.ctx().clone(); // clone: the error path outlives the request
    match apply_inner(&state, request).await {
        Ok(body) => no_store(StatusCode::CREATED, body),
        Err(err) => ctx
            .fail(err.with_context("route", "agent_model_apply"))
            .into_response(),
    }
}

async fn apply_inner(
    state: &AppState,
    request: Dispatched<ProjectCtx, ModelApplyRequest>,
) -> Result<serde_json::Value, ForgeError> {
    let path = model_path(request.raw_path())?;
    let user = caller(request.principal().user())?;
    let market = marketplace(state)?;
    // The model is the caller's own, or it does not exist for them.
    let (model_ctx, _) = bounded(state, "agent_model_load", market.load_model(path.model))
        .await?
        .ok_or_else(not_found)?;
    let model = prove(request.principal(), Action::AgentModelRead, model_ctx)?;
    let version = path
        .version
        .ok_or_else(|| param_invalid("version", "not_positive_decimal"))?;
    let stored = bounded(
        state,
        "agent_model_version",
        market.model_version(*model.id(), version),
    )
    .await?
    .ok_or_else(not_found)?;
    let selection = stored_selection(&stored.selection)?;
    charge(&state.agent_model_apply_limiter, user)?;
    let title = request.input().title.clone(); // clone: the merge request owns it
    compile_with(state, request, selection, title).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_model_path_names_one_model_and_maybe_a_version() {
        let p = |raw: &str| model_path(raw).ok();
        assert_eq!(
            p("/api/v1/user/agent-models/7"),
            Some(ModelPath {
                model: 7,
                version: None
            })
        );
        assert_eq!(
            p("/api/v1/user/agent-models/7/versions/3/export.zip"),
            Some(ModelPath {
                model: 7,
                version: Some(3)
            })
        );
        assert_eq!(
            p("/api/v1/user/agent-models/7/versions/3/apply"),
            Some(ModelPath {
                model: 7,
                version: Some(3)
            })
        );
        assert_eq!(
            p("/api/v1/user/agent-models/7/archive"),
            Some(ModelPath {
                model: 7,
                version: None
            })
        );
        for bad in [
            "/api/v1/user/agent-models/0",
            "/api/v1/user/agent-models/x/versions",
            "/api/v1/user/agent-models/7/versions/99999999999",
            "/api/v1/user/agent-models/7/other",
            "/api/v1/user/agent-models/7/versions/3/other",
        ] {
            assert!(model_path(bad).is_err(), "{bad}");
        }
    }
}
