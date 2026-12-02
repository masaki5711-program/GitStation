//! `GET …/merge-requests/{iid}/ai-risk` (plan 22 stage 1, ADR-0017
//! Amendment 2026-12-02): the auto-merge AI risk layer's newest record of
//! this merge request, in **shadow** — auto-merge does not read it yet. Its
//! outcome (`assessed`, `unavailable` = "AI 未評価", `refused`, `empty`),
//! the level (`ok` / `warn` / `stop`) and class (`leak` / `data_loss`) with
//! the evidence that was found in the diff, the model, prompt version and
//! time, and `stale` when made for another head. Read like the merge
//! request (`MergeRequestRead`). The detail of a confidential record is
//! withheld from an agent token, an act-as request and a request that
//! declares `Forge-Context-Audience: agent` (`forge_auth::authorize_advice`,
//! as the AI first pass). Reading writes nothing.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use forge_auth::MergeRequestCtx;
use forge_review::ai_risk::{
    outcome_note, AiRiskView, RiskState, StoredRisk, RISK_LABEL, WITHHELD_JA,
};
use serde::Serialize;

use super::loaders::MergeRequestRead;
use super::review;
use crate::app::AppState;
use crate::registry::Dispatched;
use crate::routes::write::{bounded, json, no_store};

/// The path after `{iid}` of [`AI_RISK`].
pub const AI_RISK_SUFFIX: &str = "/ai-risk";
/// `GET` the AI risk record of a merge request.
pub const AI_RISK: &str = "/api/v1/projects/{id}/merge-requests/{iid}/ai-risk";
/// `GET …/ai-risk`: the merge request, loaded as for a read.
pub const AI_RISK_OF: MergeRequestRead = MergeRequestRead(AI_RISK_SUFFIX);
/// What the screens say when there is no record.
pub const NO_RECORD_JA: &str = "AI の危険の判定はまだありません";

/// One evidence item, found in the diff by code.
#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AiRiskEvidenceBody {
    pub path: String,
    #[schema(required = true)]
    pub line: Option<i64>,
    /// Copied from the diff (code checked it is there).
    pub quote: String,
}

/// The newest record.
#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AiRiskRecordBody {
    /// `none` (no record), `shown`, or `withheld` (confidential, read by an
    /// agent: only the outcome and the time).
    pub state: String,
    /// "AI の危険の判定（影の記録） / AI risk assessment (shadow record)".
    pub label: String,
    /// Always true in stage 1: auto-merge does not read the record.
    pub shadow: bool,
    /// `assessed`, `unavailable` (AI 未評価: never `ok`, never a stop),
    /// `refused` or `empty` (`null` for `none`).
    #[schema(required = true)]
    pub outcome: Option<String>,
    /// What the screen says instead of a level (`none`, `withheld`, and
    /// every outcome but `assessed`).
    #[schema(required = true)]
    pub note: Option<String>,
    /// Made for another head than the current one.
    pub stale: bool,
    #[schema(required = true)]
    pub head_sha: Option<String>,
    /// The attempt for that head (an `unavailable` head is asked again, at
    /// most 3 times).
    #[schema(required = true)]
    pub attempt: Option<i64>,
    /// The model read only part of the change (hunks left out or cut for
    /// the context budget): an `ok` is then not an `ok` of the whole change.
    #[schema(required = true)]
    pub partial: Option<bool>,
    /// Rule-adjacent hunks (migrations, personal data, output, auth) the
    /// model did not read whole: an `ok` with any is a warning.
    #[schema(required = true)]
    pub adjacent_left_out: Option<i64>,
    /// A hunk was sent cut to the budget (marked for the model).
    #[schema(required = true)]
    pub hunk_cut: Option<bool>,
    /// `ok`, `warn` or `stop` (`assessed` only).
    #[schema(required = true)]
    pub level: Option<String>,
    /// `leak` or `data_loss` (`warn` and `stop` only).
    #[schema(required = true)]
    pub class: Option<String>,
    pub evidence: Vec<AiRiskEvidenceBody>,
    /// Evidence items dropped by the checks (not in the diff).
    #[schema(required = true)]
    pub dropped_evidence: Option<i64>,
    /// The model said `stop` without evidence that held: kept as `warn`.
    #[schema(required = true)]
    pub downgraded: Option<bool>,
    /// `internal` or `confidential` (people only).
    #[schema(required = true)]
    pub input_class: Option<String>,
    /// Diff hunks given to the model, and left out for the context budget.
    #[schema(required = true)]
    pub hunks_sent: Option<i64>,
    #[schema(required = true)]
    pub hunks_left_out: Option<i64>,
    /// `FG-LLM-0009` (unavailable) or the code that refused the input.
    #[schema(required = true)]
    pub error_code: Option<String>,
    /// The gateway's code behind `FG-LLM-0009`.
    #[schema(required = true)]
    pub cause_code: Option<String>,
    /// `name:tag` (`null` when nothing was asked).
    #[schema(required = true)]
    pub model: Option<String>,
    #[schema(required = true)]
    pub prompt_version: Option<i32>,
    /// UTC.
    #[schema(required = true)]
    pub created_at: Option<String>,
}

/// `GET …/merge-requests/{iid}/ai-risk`.
#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AiRiskBody {
    #[schema(minimum = 1)]
    pub iid: i64,
    /// The merge request's head now.
    #[schema(required = true)]
    pub head_sha: Option<String>,
    pub record: AiRiskRecordBody,
}

fn empty(state: &str, note: Option<&str>) -> AiRiskRecordBody {
    AiRiskRecordBody {
        state: state.to_owned(),
        label: RISK_LABEL.to_owned(),
        shadow: true,
        outcome: None,
        note: note.map(str::to_owned),
        stale: false,
        head_sha: None,
        attempt: None,
        partial: None,
        adjacent_left_out: None,
        hunk_cut: None,
        level: None,
        class: None,
        evidence: Vec::new(),
        dropped_evidence: None,
        downgraded: None,
        input_class: None,
        hunks_sent: None,
        hunks_left_out: None,
        error_code: None,
        cause_code: None,
        model: None,
        prompt_version: None,
        created_at: None,
    }
}

fn evidence(raw: &serde_json::Value) -> Vec<AiRiskEvidenceBody> {
    let Some(list) = raw.as_array() else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|e| {
            Some(AiRiskEvidenceBody {
                path: e["path"].as_str()?.to_owned(),
                line: e["line"].as_i64(),
                quote: e["quote"].as_str()?.to_owned(),
            })
        })
        .collect()
}

/// What any reader of the record sees (no level, class or evidence).
fn meta(r: &StoredRisk, state: &str, note: Option<&str>, stale: bool) -> AiRiskRecordBody {
    AiRiskRecordBody {
        outcome: Some(r.outcome.as_str().to_owned()),
        stale,
        head_sha: Some(r.head_sha.clone()), // clone: the body owns it
        attempt: Some(i64::from(r.attempt)),
        input_class: Some(r.input_class.as_str().to_owned()),
        prompt_version: Some(r.prompt_version),
        created_at: Some(r.created_at.clone()), // clone: as above
        ..empty(state, note)
    }
}

/// The body of a view (pure).
pub fn ai_risk_body(view: AiRiskView) -> AiRiskBody {
    let record = match view.risk {
        RiskState::None => empty("none", Some(NO_RECORD_JA)),
        RiskState::Withheld { record, stale } => {
            meta(&record, "withheld", Some(WITHHELD_JA), stale)
        }
        RiskState::Shown { record, stale } => {
            let r = *record;
            AiRiskRecordBody {
                level: r.level.map(|l| l.as_str().to_owned()),
                class: r.class.map(|c| c.as_str().to_owned()),
                evidence: evidence(&r.evidence),
                dropped_evidence: Some(i64::from(r.dropped_evidence)),
                downgraded: Some(r.downgraded),
                hunks_sent: Some(i64::from(r.hunks_sent)),
                hunks_left_out: Some(i64::from(r.hunks_left_out)),
                partial: Some(r.partial),
                adjacent_left_out: Some(i64::from(r.adjacent_left_out)),
                hunk_cut: Some(r.hunk_cut),
                error_code: r.error_code.clone(), // clone: the body owns it
                cause_code: r.cause_code.clone(), // clone: as above
                model: r.model.clone(),           // clone: as above
                ..meta(&r, "shown", outcome_note(r.outcome, r.partial), stale)
            }
        }
    };
    AiRiskBody {
        iid: view.iid,
        head_sha: view.head_sha,
        record,
    }
}

/// `GET …/merge-requests/{iid}/ai-risk` → `200` (module docs).
pub async fn ai_risk(state: AppState, request: Dispatched<MergeRequestCtx>) -> Response {
    let audience = crate::routes::context::audience(&request);
    let w = request.into_write();
    let built = async {
        let declared_agent = audience?.is_agent();
        let view = bounded(
            &state,
            "merge_request_ai_risk",
            review(&state)?.ai_risk(&w.proof, declared_agent),
        )
        .await?;
        json(ai_risk_body(view))
    }
    .await;
    match built {
        Ok(value) => no_store(StatusCode::OK, value),
        Err(e) => w.ctx.fail(e).into_response(),
    }
}
