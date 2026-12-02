//! The auto-merge AI risk layer's records (plan 22 stage 1, ADR-0017
//! Amendment 2026-12-02; migration 20270119100000):
//! `forge.llm_merge_risk`, append-only (inserted, never updated).
//!
//! - **The worker** (`merge_risk`): [`risk_candidates`] — open, non-draft
//!   merge requests of live projects whose auto-merge **acts** (`conditional`,
//!   or `full` — a project without a row is `full` — while the instance
//!   allows full auto-merge), whose head's version the version job has
//!   recorded, and whose head has no final record for the prompt version:
//!   `assessed`, `refused` and `empty` are final; an `unavailable` head is
//!   asked again after [`RETRY_AFTER_SECS`] × 2^(attempt − 1), at most
//!   [`MAX_ATTEMPTS`] times (the PC with Ollama wakes up). [`record`]
//!   inserts the next attempt's row (a racing second writer is ignored:
//!   `false`).
//! - **The reader** (`GET …/ai-risk`, forge-review): [`latest`] — the
//!   newest record for the merge request's current head, else its newest
//!   record (the route decides who reads its detail).
//! - **`forge doctor`** (`llm.merge_risk`): [`health`] — each head's
//!   outcome over a window (any attempt answered → `assessed`), the AI
//!   layer's response rate (plan 22 §6).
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
/// The most attempts one head gets (the table's CHECK).
pub const MAX_ATTEMPTS: i16 = 3;
/// The wait after a first `unavailable` attempt; doubled after each.
pub const RETRY_AFTER_SECS: i64 = 30 * 60;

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
                       AND r.prompt_version = $2 \
                       AND (r.outcome <> 'unavailable' OR r.attempt >= $3 \
                            OR r.created_at > now() - make_interval( \
                                 secs => $4 * power(2, r.attempt - 1)))) \
                 ORDER BY m.updated_at, m.id LIMIT $1",
            )
            .bind(limit.clamp(1, MAX_RISK_CANDIDATES))
            .bind(prompt_version)
            .bind(MAX_ATTEMPTS)
            .bind(RETRY_AFTER_SECS as f64)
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
    /// Rule-adjacent hunks left out or cut (an `ok` then is a warning).
    pub adjacent_left_out: i32,
    pub hunk_cut: bool,
    /// The model read less than the whole change.
    pub partial: bool,
    pub error_code: Option<String>,
    pub cause_code: Option<String>,
    pub llm_request_id: Option<i64>,
    pub model: Option<String>,
    pub request_id: String,
}

/// Insert `r` as the head's next attempt; `false` when another writer took
/// that attempt (nothing written).
pub async fn record(db: &Db, r: &NewRiskRecord) -> Result<bool, ForgeError> {
    const QUERY: &str = "llm.merge_risk_record";
    let written = db
        .within(QUERY, async {
            sqlx::query(
                "INSERT INTO forge.llm_merge_risk (merge_request_id, project_id, head_sha, \
                   prompt_version, outcome, level, class, evidence, dropped_evidence, downgraded, \
                   input_class, hunks_sent, hunks_left_out, error_code, cause_code, \
                   llm_request_id, model, request_id, adjacent_left_out, hunk_cut, partial, \
                   attempt) \
                 SELECT $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, \
                   $16, $17, $18, $19, $20, $21, coalesce(max(attempt), 0) + 1 \
                 FROM forge.llm_merge_risk \
                 WHERE merge_request_id = $1 AND head_sha = $3 AND prompt_version = $4 \
                 HAVING coalesce(max(attempt), 0) < $22 \
                 ON CONFLICT ON CONSTRAINT llm_merge_risk_one_per_attempt DO NOTHING",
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
            .bind(r.adjacent_left_out)
            .bind(r.hunk_cut)
            .bind(r.partial)
            .bind(MAX_ATTEMPTS)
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
    pub attempt: i16,
    pub outcome: RiskOutcome,
    pub level: Option<AiLevel>,
    pub class: Option<AiClass>,
    pub evidence: serde_json::Value,
    pub dropped_evidence: i32,
    pub downgraded: bool,
    pub input_class: InputClass,
    pub hunks_sent: i32,
    pub hunks_left_out: i32,
    pub adjacent_left_out: i32,
    pub hunk_cut: bool,
    pub partial: bool,
    pub error_code: Option<String>,
    pub cause_code: Option<String>,
    pub model: Option<String>,
    /// UTC, `YYYY-MM-DDTHH:MM:SSZ`.
    pub created_at: String,
}

fn stored_of(row: &sqlx::postgres::PgRow) -> Result<StoredRisk, sqlx::Error> {
    use sqlx::Row as _;
    let parse = |column: &'static str| {
        move |_: ()| sqlx::Error::ColumnDecode {
            index: column.to_owned(),
            source: "llm_stored_value_invalid".into(),
        }
    };
    let outcome: String = row.try_get("outcome")?;
    let level: Option<String> = row.try_get("level")?;
    let class: Option<String> = row.try_get("class")?;
    let input_class: String = row.try_get("input_class")?;
    Ok(StoredRisk {
        id: row.try_get("id")?,
        head_sha: row.try_get("head_sha")?,
        prompt_version: row.try_get("prompt_version")?,
        attempt: row.try_get("attempt")?,
        outcome: RiskOutcome::parse(&outcome)
            .ok_or(())
            .map_err(parse("outcome"))?,
        level: level
            .map(|l| AiLevel::parse(&l).ok_or(()).map_err(parse("level")))
            .transpose()?,
        class: class
            .map(|c| AiClass::parse(&c).ok_or(()).map_err(parse("class")))
            .transpose()?,
        evidence: row.try_get("evidence")?,
        dropped_evidence: row.try_get("dropped_evidence")?,
        downgraded: row.try_get("downgraded")?,
        input_class: InputClass::parse(&input_class)
            .ok_or(())
            .map_err(parse("input_class"))?,
        hunks_sent: row.try_get("hunks_sent")?,
        hunks_left_out: row.try_get("hunks_left_out")?,
        adjacent_left_out: row.try_get("adjacent_left_out")?,
        hunk_cut: row.try_get("hunk_cut")?,
        partial: row.try_get("partial")?,
        error_code: row.try_get("error_code")?,
        cause_code: row.try_get("cause_code")?,
        model: row.try_get("model")?,
        created_at: row.try_get("created_at")?,
    })
}

/// The newest record of merge request `mr` for `head` (its current head),
/// else its newest record of any head (`None`: none yet).
pub async fn latest(
    db: &Db,
    mr: MergeRequestId,
    head: Option<&str>,
) -> Result<Option<StoredRisk>, ForgeError> {
    const QUERY: &str = "llm.merge_risk_latest";
    db.within(QUERY, async {
        let row = sqlx::query(
            "SELECT id, head_sha, prompt_version, attempt, outcome, level, class, evidence, \
               dropped_evidence, downgraded, input_class, hunks_sent, hunks_left_out, \
               adjacent_left_out, hunk_cut, partial, error_code, cause_code, model, \
               to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
                 AS created_at \
             FROM forge.llm_merge_risk WHERE merge_request_id = $1 \
             ORDER BY (head_sha = $2) IS TRUE DESC, id DESC LIMIT 1",
        )
        .bind(mr.get())
        .bind(head)
        .fetch_optional(db.pool().executor())
        .await
        .map_err(|e| read_query_error(QUERY, e))?;
        row.as_ref()
            .map(stored_of)
            .transpose()
            .map_err(|e| read_query_error(QUERY, e))
    })
    .await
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

/// [`RiskHealth`] of the heads whose last record was written in the last
/// `window_secs`: a head counts once — `assessed` when any attempt
/// answered, else its final outcome, else `unavailable`.
pub async fn health(db: &Db, window_secs: i64) -> Result<RiskHealth, ForgeError> {
    const QUERY: &str = "llm.merge_risk_health";
    let rows: Vec<(String, i64)> = db
        .within(QUERY, async {
            sqlx::query_as(
                "SELECT o, count(*) FROM ( \
                   SELECT CASE WHEN bool_or(outcome = 'assessed') THEN 'assessed' \
                               WHEN bool_or(outcome = 'refused') THEN 'refused' \
                               WHEN bool_or(outcome = 'empty') THEN 'empty' \
                               ELSE 'unavailable' END AS o \
                   FROM forge.llm_merge_risk \
                   GROUP BY merge_request_id, head_sha, prompt_version \
                   HAVING max(created_at) > now() - make_interval(secs => $1)) h \
                 GROUP BY o",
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
