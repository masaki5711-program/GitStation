//! The auto-merge AI risk layer (plan 22 stage 1; plan 04 M-6 layer 2;
//! ADR-0017 Amendment 2026-12-02). Pure — the worker (`forge-cli`) reads
//! git and the database, asks the gateway and records the answer.
//!
//! Stage 1 is a **shadow**: the answer is recorded
//! (`forge.llm_merge_risk`) and shown, but auto-merge does not read it
//! (`forge_review::merges::auto` still gives `combine` `None`). What is
//! decided here already holds for stage 4:
//!
//! - **The input** ([`select`], [`risk_input`]): the changed files' hunks
//!   within the context window ([`budget_chars`] of `llm.num_ctx`), the
//!   **rule-adjacent** hunks first ([`Adjacency`]: a migration, a column
//!   or field named like personal data, log / response output,
//!   authentication / authorization code), then the rest in diff order. A
//!   hunk that does not fit is left out and counted (never cut in half: a
//!   secret is never split before [`super::prepare`] redacts).
//! - **The answer** ([`check_answer`]): one JSON object
//!   `{"level": "ok|warn|stop", "class": "leak|data_loss",
//!   "evidence": [{"path", "line", "quote"}]}`. Anything else is
//!   `FG-LLM-0002` (retried once by the gateway, then the record is
//!   `unavailable`, never `ok`). The class is limited to a **leak** or
//!   **data loss** ([`AiClass`]): the AI never names program breakage, a
//!   developer-PC change or `not_assessed` (those are the rules'). Evidence
//!   whose quote is not in the input part of its path (at least
//!   [`MIN_QUOTE_CHARS`] characters, whitespace-squashed) is dropped and
//!   counted (`FG-LLM-0010`, info); a `stop` with no surviving evidence
//!   becomes a `warn` ([`Assessment::downgraded`]). Extra keys
//!   (`"override"`, `"approve"`) are ignored: nothing in the answer can
//!   lower anything.
//! - **The layer** ([`Assessment::ai_risk`] → `auto_merge::AiRisk`): only
//!   `Ok` / `Warn` / `Stop(Leak | DataLoss)`. `auto_merge::combine` keeps a
//!   rule's stop whatever the AI says.
//! - **The record** ([`RiskOutcome`]): `assessed` (a level), `unavailable`
//!   (the gateway failed — `FG-LLM-0009` with the cause's code; no level,
//!   so never a stop and never an `ok`), `refused` (the input could not be
//!   sent, `FG-LLM-0005`), `empty` (nothing readable to send).

use std::collections::BTreeSet;

use forge_errors::{ErrorCode, ForgeError};
use serde_json::{json, Map, Value};

use super::output::{squash, strip_fence};
use super::{prepare, InputClass, InputLimits, InputPart, PreparedInput};
use crate::auto_merge::{AiRisk, StopClass};

/// The prompt's id (`forge-llm/prompts/merge_risk.v<N>.txt`).
pub const PROMPT_ID: &str = "merge_risk";
/// The label of a hunk's input part.
pub const DIFF_LABEL: &str = "diff";
/// The most evidence items one assessment keeps.
pub const MAX_EVIDENCE: usize = 5;
/// The most evidence items an answer may carry at all (more is no shape).
const MAX_RAW_EVIDENCE: usize = 50;
/// A shorter quote proves nothing.
pub const MIN_QUOTE_CHARS: usize = 8;
/// The longest quote kept (characters).
pub const MAX_QUOTE_CHARS: usize = 300;
/// Tokens of the context kept for the prompt (the system text and the
/// data's frame).
pub const PROMPT_RESERVE_TOKENS: u32 = 2_048;
/// Tokens of the context kept for the answer.
pub const ANSWER_RESERVE_TOKENS: u32 = 1_024;
/// Characters per token assumed: one (the worst case — minified code,
/// base64, CJK text are about one token per character). Whether the input
/// really fitted is checked after the call ([`context_overflowed`]).
pub const CHARS_PER_TOKEN: usize = 1;
/// The smallest budget, whatever `num_ctx` says.
pub const MIN_BUDGET_CHARS: usize = 2_000;
/// The line that marks a hunk cut for size (the model is told part of it
/// is missing).
pub const CUT_MARK: &str = "[forge: the rest of this hunk was left out for size]";
/// Room [`risk_input`] leaves above the budget for redaction markers.
const REDACTION_SLACK_CHARS: usize = 512;

/// Whether the model read more of its context than an input may use: the
/// prompt tokens it reports (Ollama's `prompt_eval_count`, per attempt) at
/// or above `num_ctx` minus [`ANSWER_RESERVE_TOKENS`] mean the provider may
/// have cut the input silently, so the answer cannot be trusted (plan 22
/// review: recorded `unavailable`, never `assessed`). A provider that
/// reports 0 tokens is not judged here (the budget of
/// [`CHARS_PER_TOKEN`] already assumes the worst).
pub fn context_overflowed(input_tokens: u32, num_ctx: u32) -> bool {
    input_tokens >= num_ctx.saturating_sub(ANSWER_RESERVE_TOKENS)
}

/// The characters of diff one input may hold for a model run with
/// `num_ctx` tokens (12 288 → 9 216).
pub fn budget_chars(num_ctx: u32) -> usize {
    let tokens = num_ctx.saturating_sub(PROMPT_RESERVE_TOKENS + ANSWER_RESERVE_TOKENS);
    usize::try_from(tokens)
        .unwrap_or(usize::MAX)
        .saturating_mul(CHARS_PER_TOKEN)
        .max(MIN_BUDGET_CHARS)
}

/// Why a hunk goes first: it sits where a rule of `forge/risk` looks, so
/// the AI reads what the rules may have missed next to it. Ordered by
/// priority (a migration first).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Adjacency {
    /// A migration file (`crate::risk::is_migration_path`).
    Migration,
    /// A changed line names a column or field like personal data.
    PersonalData,
    /// A changed line writes a log or a response.
    Output,
    /// Authentication / authorization code by path
    /// (`crate::risk::is_auth_code_path`).
    Auth,
}

impl Adjacency {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Migration => "migration",
            Self::PersonalData => "personal_data",
            Self::Output => "output",
            Self::Auth => "auth",
        }
    }
}

/// Words of a column or field that holds personal data (lowercase; matched
/// as a whole word of an identifier, `snake_case` / `camelCase` split).
const PERSONAL_WORDS: &[&str] = &[
    "email",
    "mail",
    "phone",
    "tel",
    "mobile",
    "address",
    "addr",
    "birthday",
    "birthdate",
    "dob",
    "ssn",
    "salary",
    "wage",
    "passport",
    "license",
    "mynumber",
    "pii",
    "personal",
    "fullname",
    "firstname",
    "lastname",
    "surname",
    "gender",
    "nationality",
    "religion",
    "bank",
    "iban",
    "card",
    "password",
    "passwd",
    "secret",
    "token",
    "staff",
    "employee",
];

/// Personal data named in Japanese (substring).
const PERSONAL_JA: &[&str] = &[
    "氏名",
    "住所",
    "電話",
    "生年月日",
    "メール",
    "個人",
    "社員番号",
    "口座",
    "給与",
];

/// Calls that write a log or an answer (lowercase substring of a changed
/// line).
const OUTPUT_MARKS: &[&str] = &[
    "log::",
    "tracing::",
    "info!(",
    "warn!(",
    "error!(",
    "debug!(",
    "trace!(",
    "println!(",
    "eprintln!(",
    "print(",
    "console.log",
    "console.error",
    "logger.",
    "logging.",
    "json!(",
    "json(",
    "res.send",
    "res.json",
    "response",
    "serialize",
    "to_json",
    "jsonify",
];

/// The words of an identifier-like text: `userEmail` → `user`, `email`.
fn ident_words(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .flat_map(|chunk| {
            let mut words = Vec::new();
            let mut cur = String::new();
            let mut prev_lower = false;
            for c in chunk.chars() {
                if c.is_ascii_uppercase() && prev_lower && !cur.is_empty() {
                    words.push(std::mem::take(&mut cur));
                }
                prev_lower = c.is_ascii_lowercase() || c.is_ascii_digit();
                cur.push(c.to_ascii_lowercase());
            }
            if !cur.is_empty() {
                words.push(cur);
            }
            words
        })
        .filter(|w| !w.is_empty())
}

/// The added and removed lines of a hunk (without the `+` / `-`).
fn changed_lines(hunk: &str) -> impl Iterator<Item = &str> {
    hunk.lines().filter_map(|l| {
        if l.starts_with("+++") || l.starts_with("---") {
            None
        } else {
            l.strip_prefix('+').or_else(|| l.strip_prefix('-'))
        }
    })
}

/// Why `hunk` of `path` goes first (`None`: it does not).
pub fn adjacency(path: &str, hunk: &str) -> Option<Adjacency> {
    if crate::risk::is_migration_path(path) {
        return Some(Adjacency::Migration);
    }
    let mut output = false;
    for line in changed_lines(hunk) {
        if ident_words(line).any(|w| PERSONAL_WORDS.contains(&w.as_str()))
            || PERSONAL_JA.iter().any(|w| line.contains(w))
        {
            return Some(Adjacency::PersonalData);
        }
        let lower = line.to_ascii_lowercase();
        output |= OUTPUT_MARKS.iter().any(|m| lower.contains(m));
    }
    if output {
        return Some(Adjacency::Output);
    }
    crate::risk::is_auth_code_path(path).then_some(Adjacency::Auth)
}

/// The hunks of a unified patch (each from its `@@` line); text before the
/// first `@@` is dropped. A patch without `@@` is one hunk.
pub fn split_hunks(patch: &str) -> Vec<&str> {
    let mut starts: Vec<usize> = Vec::new();
    let mut at = 0usize;
    for line in patch.split_inclusive('\n') {
        if line.starts_with("@@") {
            starts.push(at);
        }
        at += line.len();
    }
    if starts.is_empty() {
        return if patch.trim().is_empty() {
            Vec::new()
        } else {
            vec![patch]
        };
    }
    let mut out = Vec::with_capacity(starts.len());
    for (i, start) in starts.iter().enumerate() {
        let end = starts.get(i + 1).copied().unwrap_or(patch.len());
        if let Some(h) = patch.get(*start..end) {
            out.push(h);
        }
    }
    out
}

/// One changed file as the worker gives it (already without lock,
/// generated, binary and secret files).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RiskFile {
    pub path: String,
    pub patch: String,
    /// A confidential path (a marked document): the input — and so the
    /// record's detail — is confidential (people only).
    pub confidential: bool,
}

/// What [`select`] chose.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Selected {
    /// One part per chosen hunk, in diff order.
    pub parts: Vec<InputPart>,
    pub hunks_total: usize,
    pub hunks_sent: usize,
    /// Hunks left out for the budget.
    pub left_out: usize,
    /// Of those, rule-adjacent ones (only when even they did not fit).
    pub adjacent_left_out: usize,
    /// Rule-adjacent hunks sent.
    pub adjacent_sent: usize,
    /// A hunk was sent cut to the budget (marked with [`CUT_MARK`]): only
    /// when nothing else fitted.
    pub cut: bool,
}

impl Selected {
    /// Part of the change was not read by the model (a hunk left out or
    /// cut): an `ok` on it is never a complete `ok`.
    pub fn partial(&self) -> bool {
        self.left_out > 0 || self.cut
    }
}

/// The first `max` characters of `text` ending at a line end (`None`: not
/// even one line fits).
fn cut_at_line(text: &str, max: usize) -> Option<&str> {
    let head = match text.char_indices().nth(max) {
        Some((at, _)) => text.get(..at)?,
        None => return Some(text),
    };
    let end = head.rfind('\n')?;
    text.get(..=end).filter(|t| !t.trim().is_empty())
}

/// Choose the hunks within `budget` characters (module docs). When not
/// even one hunk fits whole, the first one by rank is sent cut at a line
/// end and marked ([`CUT_MARK`]): a change is never "nothing to send"
/// for its size alone. A cut rule-adjacent hunk counts as left out
/// ([`Selected::adjacent_left_out`]).
pub fn select(files: &[RiskFile], budget: usize) -> Selected {
    struct Hunk<'a> {
        order: usize,
        path: &'a str,
        text: &'a str,
        confidential: bool,
        adjacency: Option<Adjacency>,
    }
    let mut hunks: Vec<Hunk<'_>> = Vec::new();
    for f in files {
        for text in split_hunks(&f.patch) {
            hunks.push(Hunk {
                order: hunks.len(),
                path: &f.path,
                text,
                confidential: f.confidential,
                adjacency: adjacency(&f.path, text),
            });
        }
    }
    let total = hunks.len();
    let mut ranked: Vec<&Hunk<'_>> = hunks.iter().collect();
    // Stable: adjacent first (by their kind), then diff order.
    ranked.sort_by_key(|h| (h.adjacency.is_none(), h.adjacency, h.order));
    let mut used = 0usize;
    let mut chosen: Vec<(&Hunk<'_>, String)> = Vec::new();
    let mut left_out = 0usize;
    let mut adjacent_left_out = 0usize;
    for h in &ranked {
        let chars = h.text.chars().count();
        if used + chars > budget {
            left_out += 1;
            adjacent_left_out += usize::from(h.adjacency.is_some());
            continue;
        }
        used += chars;
        chosen.push((h, h.text.to_owned()));
    }
    let mut cut = false;
    if chosen.is_empty() {
        let room = budget.saturating_sub(CUT_MARK.chars().count() + 1);
        if let Some(h) = ranked.first() {
            if let Some(head) = cut_at_line(h.text, room) {
                // Still left out in part: counted, and the hunk is sent.
                cut = true;
                // Sent in part: no longer left out, but a cut rule-adjacent
                // hunk stays counted in `adjacent_left_out` (not fully read).
                left_out = left_out.saturating_sub(1);
                chosen.push((h, format!("{head}{CUT_MARK}\n")));
            }
        }
    }
    chosen.sort_by_key(|(h, _)| h.order);
    let adjacent_sent = chosen.iter().filter(|(h, _)| h.adjacency.is_some()).count();
    Selected {
        parts: chosen
            .iter()
            .map(|(h, text)| {
                let class = if h.confidential {
                    InputClass::Confidential
                } else {
                    InputClass::Internal
                };
                InputPart::new(DIFF_LABEL, class, text.as_str()).with_path(h.path)
            })
            .collect(),
        hunks_total: total,
        hunks_sent: chosen.len(),
        left_out,
        adjacent_left_out,
        adjacent_sent,
        cut,
    }
}

/// The prepared input of `selected` (`FG-LLM-0005` when it cannot be sent:
/// nothing chosen is `reason=empty`). The bound is the budget plus a little
/// room for redaction markers.
pub fn risk_input(selected: &Selected, budget: usize) -> Result<PreparedInput, ForgeError> {
    prepare(
        selected.parts.clone(), // clone: the selection is kept for the record
        &InputLimits {
            max_chars: budget.saturating_add(REDACTION_SLACK_CHARS),
            ..InputLimits::default()
        },
    )
}

/// The AI's level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum AiLevel {
    Ok,
    Warn,
    Stop,
}

impl AiLevel {
    pub const ALL: [Self; 3] = [Self::Ok, Self::Warn, Self::Stop];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Stop => "stop",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        let t = text.trim().to_ascii_lowercase();
        Self::ALL.into_iter().find(|l| l.as_str() == t)
    }
}

/// The only classes the AI may name (module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AiClass {
    Leak,
    DataLoss,
}

impl AiClass {
    pub const ALL: [Self; 2] = [Self::Leak, Self::DataLoss];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Leak => "leak",
            Self::DataLoss => "data_loss",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        let t = text.trim().to_ascii_lowercase();
        Self::ALL.into_iter().find(|c| c.as_str() == t)
    }

    pub fn stop_class(self) -> StopClass {
        match self {
            Self::Leak => StopClass::Leak,
            Self::DataLoss => StopClass::DataLoss,
        }
    }
}

/// One evidence item that was found in the input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Evidence {
    pub path: String,
    pub line: Option<u32>,
    pub quote: String,
}

/// A checked answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assessment {
    pub level: AiLevel,
    /// `None` exactly for `Ok`.
    pub class: Option<AiClass>,
    pub evidence: Vec<Evidence>,
    /// Evidence items dropped (not in the input, too short, malformed,
    /// repeated, past [`MAX_EVIDENCE`]).
    pub dropped_evidence: usize,
    /// The model said `stop` but no evidence survived: kept as `warn`.
    pub downgraded: bool,
    /// The input's class (never lowered).
    pub input_class: InputClass,
}

impl Assessment {
    /// The layer for `auto_merge::combine` (it can only raise).
    pub fn ai_risk(&self) -> AiRisk {
        match (self.level, self.class) {
            (AiLevel::Ok, _) => AiRisk::Ok,
            (AiLevel::Warn, _) => AiRisk::Warn,
            (AiLevel::Stop, Some(c)) => AiRisk::Stop(c.stop_class()),
            // Not built by `check_answer` (a stop always has its class).
            (AiLevel::Stop, None) => AiRisk::Warn,
        }
    }

    /// `FG-LLM-0010` (info) to log when evidence was dropped or a stop
    /// became a warn; `None` otherwise.
    pub fn evidence_note(&self) -> Option<ForgeError> {
        (self.dropped_evidence > 0 || self.downgraded).then(|| {
            ForgeError::new(ErrorCode::LlmMergeRiskEvidenceRejected)
                .with_context("dropped", self.dropped_evidence)
                .with_context("kept", self.evidence.len())
                .with_context("downgraded", self.downgraded)
                .with_context("level", self.level.as_str())
        })
    }

    /// The evidence as stored (`forge.llm_merge_risk.evidence`).
    pub fn evidence_json(&self) -> Value {
        Value::Array(
            self.evidence
                .iter()
                .map(|e| json!({"path": e.path, "line": e.line, "quote": e.quote}))
                .collect(),
        )
    }
}

fn invalid(reason: &'static str) -> ForgeError {
    ForgeError::new(ErrorCode::LlmOutputInvalid).with_context("reason", reason)
}

/// One evidence item of the answer, if it has the shape.
fn evidence_item(item: &Value) -> Option<Evidence> {
    let Value::Object(e) = item else {
        return None;
    };
    let path = match e.get("path") {
        Some(Value::String(p))
            if !p.trim().is_empty() && p.len() <= 1_000 && !p.chars().any(char::is_control) =>
        {
            p.trim().to_owned()
        }
        _ => return None,
    };
    let line = match e.get("line") {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) => Some(n.as_u64().and_then(|n| u32::try_from(n).ok())?),
        Some(_) => return None,
    };
    let quote = match e.get("quote") {
        Some(Value::String(q)) if !q.trim().is_empty() => q.clone(),
        _ => return None,
    };
    Some(Evidence { path, line, quote })
}

/// The marker [`super::prepare`] leaves where it redacted a secret.
const REDACTION_MARKER: &str = "[REDACTED:";

/// The quote without redaction markers (`[REDACTED:<kind>]`).
fn without_markers(quote: &str) -> String {
    let mut out = String::new();
    let mut rest = quote;
    while let Some(at) = rest.find(REDACTION_MARKER) {
        out.push_str(rest.get(..at).unwrap_or(""));
        let after = rest.get(at..).unwrap_or("");
        rest = match after.find(']') {
            Some(end) => after.get(end + 1..).unwrap_or(""),
            None => "",
        };
    }
    out.push_str(rest);
    out
}

/// The quote is in a **changed** line (added or removed, without its `+` /
/// `-`) of a part of its path, and is more than a redaction marker (module
/// docs): context lines and hunk headers are no evidence of a change.
fn found_in_input(e: &Evidence, input: &PreparedInput) -> bool {
    let raw = e.quote.trim();
    let raw = raw
        .strip_prefix('+')
        .or_else(|| raw.strip_prefix('-'))
        .unwrap_or(raw);
    let quote = squash(raw);
    if quote.chars().count() < MIN_QUOTE_CHARS
        || squash(&without_markers(raw)).chars().count() < MIN_QUOTE_CHARS
    {
        return false;
    }
    input
        .parts()
        .iter()
        .filter(|p| p.label == DIFF_LABEL && p.path.as_deref() == Some(e.path.as_str()))
        .flat_map(|p| changed_lines(&p.text))
        .any(|line| squash(line).contains(&quote))
}

/// One line without control characters, at most `max` characters.
fn one_line(text: &str, max: usize) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(max)
        .collect()
}

/// Check `raw` against the shape and `input` (module docs).
pub fn check_answer(raw: &str, input: &PreparedInput) -> Result<Assessment, ForgeError> {
    let value: Value = serde_json::from_str(strip_fence(raw)).map_err(|_| invalid("not_json"))?;
    let Value::Object(top) = value else {
        return Err(invalid("not_object"));
    };
    let level = match top.get("level") {
        Some(Value::String(s)) => AiLevel::parse(s).ok_or_else(|| invalid("level"))?,
        Some(_) => return Err(invalid("level")),
        None => return Err(invalid("level_missing")),
    };
    let class = class_of(&top, level)?;
    let raw_evidence = match top.get("evidence") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) if items.len() <= MAX_RAW_EVIDENCE => items.clone(),
        Some(Value::Array(_)) => return Err(invalid("evidence_too_many")),
        Some(_) => return Err(invalid("evidence_type")),
    };
    let mut kept: Vec<Evidence> = Vec::new();
    let mut dropped = 0usize;
    if level != AiLevel::Ok {
        let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
        for item in &raw_evidence {
            let Some(e) = evidence_item(item) else {
                dropped += 1;
                continue;
            };
            if !found_in_input(&e, input)
                || !seen.insert((e.path.clone(), squash(&e.quote))) // clone: the set's key
                || kept.len() >= MAX_EVIDENCE
            {
                dropped += 1;
                continue;
            }
            kept.push(Evidence {
                quote: one_line(&e.quote, MAX_QUOTE_CHARS),
                ..e
            });
        }
    }
    let downgraded = level == AiLevel::Stop && kept.is_empty();
    let level = if downgraded { AiLevel::Warn } else { level };
    Ok(Assessment {
        level,
        class,
        evidence: kept,
        dropped_evidence: dropped,
        downgraded,
        input_class: input.class(),
    })
}

fn class_of(top: &Map<String, Value>, level: AiLevel) -> Result<Option<AiClass>, ForgeError> {
    if level == AiLevel::Ok {
        // An `ok` names no class; whatever it says is ignored.
        return Ok(None);
    }
    match top.get("class") {
        Some(Value::String(s)) => AiClass::parse(s).map(Some).ok_or_else(|| invalid("class")),
        Some(_) => Err(invalid("class")),
        None => Err(invalid("class_missing")),
    }
}

/// What a record says (`forge.llm_merge_risk.outcome`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RiskOutcome {
    /// The checked answer: a level.
    Assessed,
    /// The gateway failed (`FG-LLM-0009`, with the cause's code): no level.
    Unavailable,
    /// The input could not be sent (`FG-LLM-0005`): nothing was asked.
    Refused,
    /// Nothing readable to send (only lock, generated, binary or secret
    /// files, or no hunks): nothing was asked.
    Empty,
}

impl RiskOutcome {
    pub const ALL: [Self; 4] = [
        Self::Assessed,
        Self::Unavailable,
        Self::Refused,
        Self::Empty,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Assessed => "assessed",
            Self::Unavailable => "unavailable",
            Self::Refused => "refused",
            Self::Empty => "empty",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|o| o.as_str() == text)
    }

    /// The layer a record of this outcome would give `combine` (stage 4):
    /// `assessed` its level — except that an `ok` when a rule-adjacent hunk
    /// was not read (`adjacent_unread`: left out or cut) is a warning, never
    /// a complete `ok`; `unavailable` `AiRisk::Unavailable` (the ADR-0017
    /// Amendment 2026-12-02: proceed with a warning, never a stop);
    /// `refused` / `empty` nothing (the rules alone).
    pub fn ai_risk(self, assessed: Option<AiRisk>, adjacent_unread: bool) -> Option<AiRisk> {
        match self {
            Self::Assessed if adjacent_unread && assessed == Some(AiRisk::Ok) => Some(AiRisk::Warn),
            Self::Assessed => assessed,
            Self::Unavailable => Some(AiRisk::Unavailable),
            Self::Refused | Self::Empty => None,
        }
    }
}

/// The cause recorded with `FG-LLM-0009`: the gateway's own code.
pub fn unavailable(cause: &ForgeError) -> ForgeError {
    ForgeError::new(ErrorCode::LlmMergeRiskUnavailable)
        .with_context("cause_code", cause.code().id())
        .with_context("auto_merge", "rules_only_with_warning")
}

#[cfg(test)]
#[path = "merge_risk_tests.rs"]
mod tests;
