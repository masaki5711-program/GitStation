//! The auto-merge AI risk layer around the model (plan 22 stage 1,
//! ADR-0017 Amendment 2026-12-02): which changed files are given to the
//! model, and what a reader of a merge request is shown.
//!
//! - **The files** ([`risk_files`]): the diff `merge base..head` without
//!   lock, generated, binary and secret-looking files (the same exclusions
//!   as the first pass, `ai_review::excluded_kind`) and without patches git
//!   did not give. A confidential path (a marked document) is given as
//!   confidential, so the record's detail is people-only. The hunks are
//!   chosen by `forge_core::llm::merge_risk::select` (rule-adjacent first,
//!   within the context budget).
//! - **The view** (`Review::ai_risk`, `GET …/merge-requests/{iid}/ai-risk`,
//!   `MergeRequestRead`): the newest record of the merge request — its
//!   outcome, level, class and evidence, labelled as shadow (auto-merge does
//!   not read it in stage 1) and `stale` when made for another head. The
//!   detail of a confidential record is withheld from an agent token, an
//!   act-as request and a request that declares `Forge-Context-Audience:
//!   agent` (`forge_auth::authorize_advice`, as the AI first pass): such a
//!   reader learns only that a record exists, its outcome and its time.
//!   `unavailable` says `AI 未評価` with the code; it is never shown as
//!   `ok`. Reading writes nothing.

use forge_core::llm::merge_risk::{RiskFile, RiskOutcome};
pub use forge_db::llm::merge_risk::StoredRisk;
use forge_errors::{ErrorCode, ForgeError};
use forge_git::browse::Diff;

use crate::ai_review::excluded_kind;

/// The label every AI risk record carries.
pub const RISK_LABEL: &str = "AI の危険の判定（影の記録） / AI risk assessment (shadow record)";
/// What a reader sees for an unavailable record (plan 22 decision 1).
pub const NOT_ASSESSED_JA: &str = "AI 未評価";
/// What a reader sees for a confidential record read by an agent.
pub const WITHHELD_JA: &str = crate::ai_review::WITHHELD_JA;
/// What a reader sees for an answer on part of the change.
pub const PARTIAL_JA: &str = "差分の一部だけを AI に渡した判定です（全体の判定ではありません）";

/// The files given to the model and how many were left out by kind.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RiskFiles {
    pub files: Vec<RiskFile>,
    pub excluded: usize,
}

/// The changed files of `diff` that may be given (module docs).
pub fn risk_files(diff: &Diff, confidential: impl Fn(&str) -> bool) -> RiskFiles {
    let mut out = RiskFiles::default();
    for f in &diff.files {
        let path = f
            .new_path
            .as_deref()
            .or(f.old_path.as_deref())
            .unwrap_or("");
        let by_kind = excluded_kind(path).is_some()
            || f.old_path.as_deref().and_then(excluded_kind).is_some();
        let patch = match (&f.patch, f.omitted) {
            (Some(p), None) if !by_kind && !f.binary => p,
            _ => {
                out.excluded += 1;
                continue;
            }
        };
        if patch.trim().is_empty() {
            continue; // a mode change or a pure rename: nothing to read
        }
        let marked = confidential(path) || f.old_path.as_deref().is_some_and(&confidential);
        out.files.push(RiskFile {
            path: path.to_owned(),
            patch: patch.clone(), // clone: the input owns its text
            confidential: marked,
        });
    }
    out
}

/// What the reader is shown of the newest record.
#[derive(Debug, Clone, PartialEq)]
pub enum RiskState {
    /// No record yet (auto-merge does not act, the LLM is disabled or the
    /// worker has not reached the head).
    None,
    Shown {
        record: Box<StoredRisk>,
        stale: bool,
    },
    /// A confidential record read by an agent: no level, class or evidence.
    Withheld {
        record: Box<StoredRisk>,
        stale: bool,
    },
}

/// `GET …/merge-requests/{iid}/ai-risk` (`Review::ai_risk`).
#[derive(Debug, Clone, PartialEq)]
pub struct AiRiskView {
    pub iid: i64,
    pub head_sha: Option<String>,
    pub risk: RiskState,
}

/// The note a record shows beside or instead of a level (`None`: a
/// complete assessment). `partial`: the model read part of the change.
pub fn outcome_note(outcome: RiskOutcome, partial: bool) -> Option<&'static str> {
    match outcome {
        RiskOutcome::Assessed if partial => Some(PARTIAL_JA),
        RiskOutcome::Assessed => None,
        RiskOutcome::Unavailable => Some(NOT_ASSESSED_JA),
        RiskOutcome::Refused => Some("AI に渡せない入力のため判定していません"),
        RiskOutcome::Empty => Some("AI に渡せる差分がないため判定していません"),
    }
}

impl crate::Review {
    /// `GET …/merge-requests/{iid}/ai-risk` (`MergeRequestRead`, module
    /// docs). `declared_agent`: `Forge-Context-Audience: agent`.
    pub async fn ai_risk(
        &self,
        proof: &forge_auth::Authorized<forge_auth::MergeRequestCtx>,
        declared_agent: bool,
    ) -> Result<AiRiskView, ForgeError> {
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
        let Some(record) =
            forge_db::llm::merge_risk::latest(&self.db, mr.id, mr.head_sha.as_deref()).await?
        else {
            return Ok(AiRiskView {
                iid,
                head_sha: mr.head_sha,
                risk: RiskState::None,
            });
        };
        // The detail is decided again on this merge request (the record's
        // own subject): a confidential record is people-only.
        let reader = authorize_advice(
            proof.principal(),
            Action::MergeRequestRead,
            &proof.ctx().resource(),
            declared_agent,
        )?;
        let stale = mr.head_sha.as_deref() != Some(record.head_sha.as_str());
        let risk = if reader == AdviceReader::Agent && !record.input_class.shown_to_agents() {
            RiskState::Withheld {
                record: Box::new(record),
                stale,
            }
        } else {
            RiskState::Shown {
                record: Box::new(record),
                stale,
            }
        };
        Ok(AiRiskView {
            iid,
            head_sha: mr.head_sha,
            risk,
        })
    }
}

#[cfg(test)]
#[path = "ai_risk_tests.rs"]
mod tests;
