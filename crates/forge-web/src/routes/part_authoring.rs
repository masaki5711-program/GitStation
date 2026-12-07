//! Browser part authoring (plan 16 §11.2 P1, ADR-0032 Amendment 2026-12-07
//! P1; `forge_marketplace::authoring`):
//!
//! - `POST /api/v1/community-parts/drafts/check` `{kind, name,
//!   description, body, version}` (`AgentPartAuthorCheck`: every signed-in
//!   account, `read_api`): the files the server would write under the
//!   caller's own namespace and every problem the publication would refuse
//!   (`publishable` when none). Writes nothing. 60 a minute per caller
//!   (`FG-WEB-0010`).
//! - `POST /api/v1/community-parts/{user}/{name}/author` `{kind,
//!   description, body, version}` (`AgentPartAuthorPublish`: the
//!   namespace's owner, a person in a web session; another person's
//!   namespace 404): the part written into the private `<user>/agent-parts`
//!   (created on first use) as one commit and an annotated tag, recorded as
//!   the caller's push and published as a community version — `201`. All
//!   checks run before git writes anything; `FG-AGENT-0020` when the
//!   repository cannot be prepared, `FG-AGENT-0021` when the record or the
//!   publication failed after git (the same request again finishes it).
//!   10 an hour per caller, charged once the draft rendered. The push's
//!   content checks (blob size, secret rules) run on the rendered files.

use axum::http::request::Parts;
use axum::http::StatusCode;
use axum::response::Response;
use forge_auth::{InstanceCtx, ParentCtx};
use forge_core::UserId;
use forge_errors::{ErrorCode, ForgeError};
use forge_marketplace::{Draft, PartAuthor};
use serde::{Deserialize, Serialize};

use crate::app::AppState;
use crate::body::param_invalid;
use crate::registry::{BodyLoader, Dispatched, LoadFuture};
use crate::routes::agent_parts::{
    detail_body, found, marketplace, request_of, respond, valid_slug, AgentPartVersionDetailBody,
};
use crate::routes::write::{absent, bounded, json};

/// `POST` the check of a draft.
pub const CHECK: &str = "/api/v1/community-parts/drafts/check";
/// `POST` write and publish a draft.
pub const AUTHOR: &str = "/api/v1/community-parts/{user}/{name}/author";
const PREFIX: &str = "/api/v1/community-parts/";
/// A whole Markdown body, JSON-escaped (`body::LARGE_BODY_ROUTES`).
pub const MAX_BODY: usize = 256 * 1024;
/// Checks per caller per minute.
pub const CHECK_LIMIT: u32 = 60;
pub const CHECK_WINDOW: std::time::Duration = std::time::Duration::from_secs(60);
/// Publications per caller per hour.
pub const AUTHOR_LIMIT: u32 = 10;
pub const AUTHOR_WINDOW: std::time::Duration = std::time::Duration::from_secs(3600);

/// The check route's per-caller limiter.
pub fn check_limiter() -> crate::routes::namespaces::CallerLimiter {
    crate::routes::namespaces::CallerLimiter::new("part_draft_check", CHECK_LIMIT, CHECK_WINDOW)
}

/// The author route's per-caller limiter.
pub fn author_limiter() -> crate::routes::namespaces::CallerLimiter {
    crate::routes::namespaces::CallerLimiter::new("part_author", AUTHOR_LIMIT, AUTHOR_WINDOW)
}

/// `POST …/drafts/check`.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct DraftCheckRequest {
    /// skill, command, agent or rule.
    pub kind: String,
    /// The part's name: `[a-z0-9-]`, 1..=64, the slug is `@<you>/<name>`.
    pub name: String,
    /// One line, 1..=300 characters (the front matter's `description`).
    pub description: String,
    /// The Markdown body after the front matter (at most 64 KiB).
    pub body: String,
    /// `x.y.z`.
    pub version: String,
}

/// `POST …/{user}/{name}/author`.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AuthorRequest {
    /// skill, command, agent or rule (a published part keeps its kind).
    pub kind: String,
    /// One line, 1..=300 characters.
    pub description: String,
    /// The Markdown body (at most 64 KiB).
    pub body: String,
    /// `x.y.z`, not published yet.
    pub version: String,
}

/// One file the server writes.
#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct DraftFileBody {
    /// The path inside the part (`part.toml`, `.claude/…`).
    pub path: String,
    pub content: String,
}

/// One problem the publication would refuse.
#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct DraftProblemBody {
    /// `FG-AGENT-0018`, `FG-AGENT-0001`, …
    pub error_code: String,
    /// The machine reason (`community_destructive_instruction`, …).
    pub reason: String,
    /// What it is about (a rule and line, a key, a path), when known.
    #[schema(required = true)]
    pub subject: Option<String>,
    /// The code's user message in the request's language.
    pub message: String,
}

/// The check's answer.
#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct DraftVerdictBody {
    /// `@<you>/<name>`.
    pub slug: String,
    /// No problem: publishing would take it.
    pub publishable: bool,
    /// `sha256:<hex>` when the part parsed.
    #[schema(required = true)]
    pub digest: Option<String>,
    pub files: Vec<DraftFileBody>,
    pub problems: Vec<DraftProblemBody>,
}

/// The published version and where it was written.
#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AuthoredBody {
    pub version: AgentPartVersionDetailBody,
    /// `<user>/agent-parts`.
    pub project_path: String,
    #[schema(minimum = 1)]
    pub project_id: i64,
    /// The commit on `main` the tag names.
    pub commit: String,
    /// `<name>/v<version>`.
    pub tag: String,
    /// The parts repository was created by this request.
    pub repository_created: bool,
    /// An earlier request had written the commit and tag; this one finished
    /// the publication.
    pub resumed: bool,
}

/// `POST …/drafts/check`: decided on the instance.
pub struct CheckOf;

impl BodyLoader<AppState, DraftCheckRequest> for CheckOf {
    type Ctx = InstanceCtx;
    fn load<'a>(
        &'a self,
        _: &'a AppState,
        _: &'a Parts,
        _: &'a DraftCheckRequest,
        _: Option<UserId>,
    ) -> LoadFuture<'a, InstanceCtx> {
        Box::pin(async { Ok(found(InstanceCtx)) })
    }
}

/// `{user}` and `{name}` of `…/{user}/{name}/author`.
fn author_path(raw: &str) -> Result<(&str, &str), ForgeError> {
    let segments: Vec<&str> = raw
        .strip_prefix(PREFIX)
        .map(|rest| rest.split('/').collect())
        .unwrap_or_default();
    match segments.as_slice() {
        [user, name, "author"] if valid_slug(user) && valid_slug(name) => Ok((user, name)),
        _ => Err(param_invalid("slug", "invalid")),
    }
}

/// `POST …/{user}/{name}/author`: the personal namespace of `{user}`.
pub struct AuthorOf;

impl BodyLoader<AppState, AuthorRequest> for AuthorOf {
    type Ctx = ParentCtx;
    fn load<'a>(
        &'a self,
        state: &'a AppState,
        parts: &'a Parts,
        _: &'a AuthorRequest,
        _: Option<UserId>,
    ) -> LoadFuture<'a, ParentCtx> {
        Box::pin(async move {
            let (user, _) = author_path(parts.uri.path())?;
            let loaded = bounded(
                state,
                "part_author_namespace_load",
                marketplace(state)?.load_author_namespace(user),
            )
            .await?;
            Ok(match loaded {
                Some(ctx) => found(ctx),
                None => absent::<ParentCtx>(),
            })
        })
    }
}

fn caller(user: Option<UserId>) -> Result<UserId, ForgeError> {
    user.ok_or_else(|| {
        ForgeError::new(ErrorCode::Internal).with_context("reason", "proof_without_user")
    })
}

/// `POST /api/v1/community-parts/drafts/check` → `200` the verdict.
pub async fn check(
    state: AppState,
    request: Dispatched<InstanceCtx, DraftCheckRequest>,
) -> Response {
    let w = request.into_write();
    let lang = w.ctx.lang;
    let built = async {
        let user = caller(w.proof.principal().user())?;
        if let Err(retry) = state
            .part_check_limiter
            .check(user, std::time::Instant::now())
        {
            return Err(state.part_check_limiter.refused(retry));
        }
        let input = &w.input;
        let draft = Draft {
            kind: &input.kind,
            description: &input.description,
            body: &input.body,
            version: &input.version,
        };
        let verdict = bounded(
            &state,
            "part_draft_check",
            marketplace(&state)?.check_draft(user, &input.name, &draft),
        )
        .await?;
        json(DraftVerdictBody {
            slug: verdict.rendered.slug,
            publishable: verdict.problems.is_empty(),
            digest: verdict.digest,
            files: verdict
                .rendered
                .files
                .into_iter()
                .map(|(path, content)| DraftFileBody { path, content })
                .collect(),
            problems: verdict
                .problems
                .into_iter()
                .map(|p| DraftProblemBody {
                    error_code: p.code.id().to_owned(),
                    reason: p.reason.to_owned(),
                    subject: p.subject.map(|s| s.chars().take(200).collect()),
                    message: p.code.user_message(lang).to_owned(),
                })
                .collect(),
        })
    }
    .await;
    respond(&w.ctx, StatusCode::OK, built)
}

/// `POST /api/v1/community-parts/{user}/{name}/author` → `201`.
pub async fn author(state: AppState, request: Dispatched<ParentCtx, AuthorRequest>) -> Response {
    let path = request.raw_path().to_owned();
    let w = request.into_write();
    let built = async {
        let (_, name) = author_path(&path)?;
        let user = caller(w.proof.principal().user())?;
        let market = marketplace(&state)?;
        let smart = state.smart_http.as_deref().ok_or_else(|| {
            ForgeError::new(ErrorCode::Internal).with_context("reason", "smart_http_unconfigured")
        })?;
        let push = smart.push.as_ref().ok_or_else(|| {
            ForgeError::new(ErrorCode::Internal).with_context("reason", "push_unconfigured")
        })?;
        let author = PartAuthor::new(
            market.clone(),
            smart.git.clone(),
            smart.storage.clone(),
            std::sync::Arc::clone(&push.recorder),
        )
        .with_max_blob_bytes(smart.limits.push_max_blob_bytes);
        // Charged once the draft rendered (review of 091ddffc).
        let limiter = &state.part_author_limiter;
        let charge = || {
            limiter
                .check(user, std::time::Instant::now())
                .map_err(|retry| limiter.refused(retry))
        };
        let input = &w.input;
        let draft = Draft {
            kind: &input.kind,
            description: &input.description,
            body: &input.body,
            version: &input.version,
        };
        let authored = author
            .author(&request_of(&w), &w.proof, name, &draft, charge)
            .await?;
        json(AuthoredBody {
            version: detail_body(authored.detail),
            project_path: authored.project_path,
            project_id: authored.project.get(),
            commit: authored.commit,
            tag: authored.tag,
            repository_created: authored.repository_created,
            resumed: authored.resumed,
        })
    }
    .await;
    respond(&w.ctx, StatusCode::CREATED, built)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_author_path_names_one_user_and_name() {
        assert_eq!(
            author_path("/api/v1/community-parts/alice/notes/author").expect("ok"),
            ("alice", "notes")
        );
        assert!(author_path("/api/v1/community-parts/alice/notes").is_err());
        assert!(author_path("/api/v1/community-parts/Alice/notes/author").is_err());
        assert!(author_path("/api/v1/community-parts/alice/notes/author/x").is_err());
        assert!(author_path("/api/v1/community-parts/a.b/notes/author").is_err());
    }
}
