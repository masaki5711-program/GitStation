//! The auto-merge AI risk layer's records (plan 22 stage 1, ADR-0017
//! Amendment 2026-12-02; migration 20270119100000):
//! `forge.llm_merge_risk`, append-only (inserted, never updated).
//!
//! - **The worker** (`merge_risk`): [`risk_candidates`] — open, non-draft
//!   merge requests of live projects whose auto-merge **acts** (`conditional`,
//!   or `full` — a project without a row is `full` — while the instance
//!   allows full auto-merge), whose head's version the version job has
//!   recorded, and whose head has no record for the prompt version yet: one
//!   record per head, whatever its outcome (an `unavailable` head is not
//!   asked again; the next push is). [`record`] inserts it (a second one
//!   for the same head is ignored: `false`).
//! - **The reader** (`GET …/ai-risk`, forge-review): [`latest`] — the
//!   newest record of a merge request (the route decides who reads its
//!   detail).
//! - **`forge doctor`** (`llm.merge_risk`): [`health`] — the outcomes over
//!   a window (the AI layer's response rate, plan 22 §6).
//!
//! Auto-merge does not read these records in stage 1 (shadow). The input
//! is never stored: only the evidence that was found in it.

use forge_core::llm::merge_risk::{AiClass, AiLevel, RiskOutcome};
use forge_core::llm::InputClass;
use forge_core::{MergeRequestId, ProjectId};
use forge_errors::ForgeError;

use super::stored_invalid;
use crate::{query_error, read_query_error, Db};

/// The most merge requests one worker pass looks at.
pub const MAX_RISK_CANDIDATES: i64 = 20;

/// A merge request whose head waits for its assessment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RiskCandidate {
    pub mr: MergeRequestId,
    pub project: ProjectId,
    pub iid: i64,
    pub head_sha: String,
}

/// The candidates (module docs), the least recently updated first, at most
/// `limit` (≤ [`MAX_RISK_CANDIDATES`]).
pub async fn risk_candidates(
    db: &Db,
    limit: i64,
    prompt_version: i32,
) -> Result<Vec<RiskCandidate>, ForgeError> {
    const QUERY: &str = "llm.merge_risk_candidates";
    let rows: Vec<(i64, i64, i64, String)> = db
        .within(QUERY, async {
            sqlx::query_as(
                "SELECT m.id, m.project_id, m.iid, m.head_sha \
                 FROM forge.merge_requests m \
                   JOIN forge.projects p ON p.id = m.project_id AND p.deleted_at IS NULL \
                   JOIN forge.auto_merge_instance i ON i.id = 1 \
                   LEFT JOIN forge.project_auto_merge a ON a.project_id = m.project_id \
                 WHERE m.state = 'open' AND NOT m.draft AND m.head_sha IS NOT NULL \
                   AND (coalesce(a.mode, 'full') = 'conditional' \
                        OR (coalesce(a.mode, 'full') = 'full' AND i.allow_full_auto)) \
                   AND EXISTS ( \
                     SELECT 1 FROM forge.merge_request_versions v \
                     WHERE v.merge_request_id = m.id AND v.head_sha = m.head_sha \
                       AND v.base_sha IS NOT NULL) \
                   AND NOT EXISTS ( \
                     SELECT 1 FROM forge.llm_merge_risk r \
                     WHERE r.merge_request_id = m.id AND r.head_sha = m.head_sha \
                       AND r.prompt_version = $2) \
                 ORDER BY m.updated_at, m.id LIMIT $1",
            )
            .bind(limit.clamp(1, MAX_RISK_CANDIDATES))
            .bind(prompt_version)
            .fetch_all(db.pool().executor())
            .await
            .map_err(|e| read_query_error(QUERY, e))
        })
        .await?;
    Ok(rows
        .into_iter()
        .map(|(mr, project, iid, head_sha)| RiskCandidate {
            mr: MergeRequestId::new(mr),
            project: ProjectId::new(project),
            iid,
            head_sha,
        })
        .collect())
}

/// One record to write.
#[derive(Debug, Clone, PartialEq)]
pub struct NewRiskRecord {
    pub mr: MergeRequestId,
    pub project: ProjectId,
    pub head_sha: String,
    pub prompt_version: i32,
    pub outcome: RiskOutcome,
    pub level: Option<AiLevel>,
    pub class: Option<AiClass>,
    /// `[{path, line, quote}]` (at most 5).
    pub evidence: serde_json::Value,
    pub dropped_evidence: i32,
    pub downgraded: bool,
    pub input_class: InputClass,
    pub hunks_sent: i32,
    pub hunks_left_out: i32,
    pub error_code: Option<String>,
    pub cause_code: Option<String>,
    pub llm_request_id: Option<i64>,
    pub model: Option<String>,
    pub request_id: String,
}

/// Insert `r`; `false` when the head already has a record for the prompt
/// version (nothing written).
pub async fn record(db: &Db, r: &NewRiskRecord) -> Result<bool, ForgeError> {
    const QUERY: &str = "llm.merge_risk_record";
    let written = db
        .within(QUERY, async {
            sqlx::query(
                "INSERT INTO forge.llm_merge_risk (merge_request_id, project_id, head_sha, \
                   prompt_version, outcome, level, class, evidence, dropped_evidence, downgraded, \
                   input_class, hunks_sent, hunks_left_out, error_code, cause_code, \
                   llm_request_id, model, request_id) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, \
                   $16, $17, $18) \
                 ON CONFLICT ON CONSTRAINT llm_merge_risk_one_per_head DO NOTHING",
            )
            .bind(r.mr.get())
            .bind(r.project.get())
            .bind(&r.head_sha)
            .bind(r.prompt_version)
            .bind(r.outcome.as_str())
            .bind(r.level.map(AiLevel::as_str))
            .bind(r.class.map(AiClass::as_str))
            .bind(&r.evidence)
            .bind(r.dropped_evidence)
            .bind(r.downgraded)
            .bind(r.input_class.as_str())
            .bind(r.hunks_sent)
            .bind(r.hunks_left_out)
            .bind(&r.error_code)
            .bind(&r.cause_code)
            .bind(r.llm_request_id)
            .bind(&r.model)
            .bind(&r.request_id)
            .execute(db.write_pool())
            .await
            .map_err(|e| query_error(QUERY, e))
        })
        .await?;
    Ok(written.rows_affected() == 1)
}

/// A stored record, as a reader sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredRisk {
    pub id: i64,
    pub head_sha: String,
    pub prompt_version: i32,
    pub outcome: RiskOutcome,
    pub level: Option<AiLevel>,
    pub class: Option<AiClass>,
    pub evidence: serde_json::Value,
    pub dropped_evidence: i32,
    pub downgraded: bool,
    pub input_class: InputClass,
    pub hunks_sent: i32,
    pub hunks_left_out: i32,
    pub error_code: Option<String>,
    pub cause_code: Option<String>,
    pub model: Option<String>,
    /// UTC, `YYYY-MM-DDTHH:MM:SSZ`.
    pub created_at: String,
}

type StoredRow = (
    i64,
    String,
    i32,
    String,
    Option<String>,
    Option<String>,
    serde_json::Value,
    i32,
    bool,
    String,
    i32,
    i32,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
);

/// The newest record of merge request `mr` (`None`: none yet).
pub async fn latest(db: &Db, mr: MergeRequestId) -> Result<Option<StoredRisk>, ForgeError> {
    const QUERY: &str = "llm.merge_risk_latest";
    let row: Option<StoredRow> = db
        .within(QUERY, async {
            sqlx::query_as(
                "SELECT id, head_sha, prompt_version, outcome, level, class, evidence, \
                   dropped_evidence, downgraded, input_class, hunks_sent, hunks_left_out, \
                   error_code, cause_code, model, \
                   to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
                 FROM forge.llm_merge_risk WHERE merge_request_id = $1 \
                 ORDER BY id DESC LIMIT 1",
            )
            .bind(mr.get())
            .fetch_optional(db.pool().executor())
            .await
            .map_err(|e| read_query_error(QUERY, e))
        })
        .await?;
    let Some((
        id,
        head_sha,
        prompt_version,
        outcome,
        level,
        class,
        evidence,
        dropped_evidence,
        downgraded,
        input_class,
        hunks_sent,
        hunks_left_out,
        error_code,
        cause_code,
        model,
        created_at,
    )) = row
    else {
        return Ok(None);
    };
    Ok(Some(StoredRisk {
        id,
        head_sha,
        prompt_version,
        outcome: RiskOutcome::parse(&outcome).ok_or_else(|| stored_invalid("outcome"))?,
        level: level
            .map(|l| AiLevel::parse(&l).ok_or_else(|| stored_invalid("level")))
            .transpose()?,
        class: class
            .map(|c| AiClass::parse(&c).ok_or_else(|| stored_invalid("class")))
            .transpose()?,
        evidence,
        dropped_evidence,
        downgraded,
        input_class: InputClass::parse(&input_class)
            .ok_or_else(|| stored_invalid("input_class"))?,
        hunks_sent,
        hunks_left_out,
        error_code,
        cause_code,
        model,
        created_at,
    }))
}

/// The records of a window, by outcome (`forge doctor`, plan 22 §6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RiskHealth {
    pub assessed: i64,
    pub unavailable: i64,
    pub refused: i64,
    pub empty: i64,
}

impl RiskHealth {
    /// The share of asked heads that got an answer, in percent (`None`:
    /// nothing was asked). `refused` and `empty` were not asked.
    pub fn response_percent(&self) -> Option<i64> {
        let asked = self.assessed + self.unavailable;
        (asked > 0).then(|| self.assessed * 100 / asked)
    }
}

/// [`RiskHealth`] of the records written in the last `window_secs`.
pub async fn health(db: &Db, window_secs: i64) -> Result<RiskHealth, ForgeError> {
    const QUERY: &str = "llm.merge_risk_health";
    let rows: Vec<(String, i64)> = db
        .within(QUERY, async {
            sqlx::query_as(
                "SELECT outcome, count(*) FROM forge.llm_merge_risk \
                 WHERE created_at > now() - make_interval(secs => $1) GROUP BY outcome",
            )
            .bind(window_secs.max(1) as f64)
            .fetch_all(db.pool().executor())
            .await
            .map_err(|e| read_query_error(QUERY, e))
        })
        .await?;
    let mut h = RiskHealth::default();
    for (outcome, n) in rows {
        match RiskOutcome::parse(&outcome).ok_or_else(|| stored_invalid("outcome"))? {
            RiskOutcome::Assessed => h.assessed = n,
            RiskOutcome::Unavailable => h.unavailable = n,
            RiskOutcome::Refused => h.refused = n,
            RiskOutcome::Empty => h.empty = n,
        }
    }
    Ok(h)
}

#[cfg(test)]
#[path = "merge_risk_tests.rs"]
mod tests;
