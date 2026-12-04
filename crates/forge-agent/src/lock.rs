//! `.gitstation/agent.lock.json` (plan 09 §4, plan 16 §3, ADR-0032 §6) and
//! its verification against the working tree.
//!
//! ```json
//! {
//!   "schema_version": 1,
//!   "project_id": 12, "project_type": "system", "linked_specs": ["spec/a.md"],
//!   "parts": [{
//!     "slug": "format-on-save", "kind": "hook", "version": "1.2.3",
//!     "requires": [], "capabilities": ["exec"],
//!     "digest": "sha256:…", "key_id": "k1", "signature": "<base64>",
//!     "selected_by": "rule", "reason": "project_type=system",
//!     "files": [{"path": ".claude/hooks/format-on-save.js", "sha256": "…"}]
//!   }],
//!   "custom": [{"path": ".claude/rules/local.md", "sha256": "…", "approved_by": "alice"}]
//! }
//! ```
//!
//! The chain checked: each working-tree file's SHA-256 = the lock's → the
//! part's digest recomputed from its manifest fields and file hashes = the
//! lock's digest → the Ed25519 signature of that digest by `key_id` holds.
//! Every managed file (`.claude/**`, `CLAUDE.md`, `.mcp.json`) is either a
//! part's file or a `custom` one; anything else is `unmanaged_file`.

use std::collections::{BTreeMap, BTreeSet};

use forge_errors::ErrorCode;
use serde::Deserialize;

use crate::manifest::manifest_from_parts;
use crate::scan::markdown_runs_commands;
use crate::{
    case_key, check_install_path, check_tier, check_tier_content, digest, is_managed_path, sha256,
    unhex32, verify_part_signature, Digest, KeyRing, Problem, Tier,
};

/// Whether a managed file can run code or change what runs: anything but
/// Markdown that runs no command (hooks in front matter, `` !` ``).
fn runs_code(path: &str, bytes: &[u8]) -> bool {
    let key = case_key(path);
    if !key.ends_with(".md") {
        return true;
    }
    std::str::from_utf8(bytes).map_or(true, markdown_runs_commands)
}

/// Where the lock lives in a repository.
pub const LOCK_PATH: &str = ".gitstation/agent.lock.json";

const MAX_LOCK_PARTS: usize = 500;

/// The lock file.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lock {
    pub schema_version: u32,
    #[serde(default)]
    pub project_id: Option<i64>,
    #[serde(default)]
    pub project_type: Option<String>,
    #[serde(default)]
    pub linked_specs: Vec<String>,
    #[serde(default)]
    pub parts: Vec<LockPart>,
    #[serde(default)]
    pub custom: Vec<LockFile>,
}

/// One part version the repository uses.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockPart {
    pub slug: String,
    pub kind: String,
    pub version: String,
    #[serde(default)]
    pub requires: Vec<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    pub digest: String,
    pub key_id: String,
    pub signature: String,
    /// `rule` / `user` / `llm` (the builder's choice, plan 09 §4).
    #[serde(default)]
    pub selected_by: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
    /// `community` for an unreviewed part (plan 16 §10); absent: official.
    #[serde(default)]
    pub tier: Option<String>,
    pub files: Vec<LockFile>,
}

/// One file the lock pins.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockFile {
    pub path: String,
    pub sha256: String,
    /// For a `custom` file: who approved it (checked by the server, A7).
    #[serde(default)]
    pub approved_by: Option<String>,
    /// For a part's file that several parts write together (a merged JSON
    /// file, A7): this part's own text, whose SHA-256 is `sha256` — the
    /// working-tree file is the merge of every part's text.
    #[serde(default)]
    pub content: Option<String>,
}

impl Lock {
    /// Parse the lock; a malformed one is `FG-AGENT-0007 lock_invalid`.
    pub fn parse(bytes: &[u8]) -> Result<Lock, Problem> {
        let lock: Lock = serde_json::from_slice(bytes).map_err(|e| {
            Problem::new(
                ErrorCode::AgentLockMismatch,
                "lock_invalid",
                Some(format!("line {} column {}", e.line(), e.column())),
            )
        })?;
        if lock.schema_version != 1 {
            return Err(Problem::new(
                ErrorCode::AgentLockMismatch,
                "lock_version_unsupported",
                Some(lock.schema_version.to_string()),
            ));
        }
        if lock.parts.len() > MAX_LOCK_PARTS {
            return Err(Problem::new(
                ErrorCode::AgentLockMismatch,
                "lock_invalid",
                Some("too_many_parts".to_owned()),
            ));
        }
        Ok(lock)
    }
}

/// What [`verify_lock`] checked and found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LockReport {
    pub parts: usize,
    pub files: usize,
    pub problems: Vec<Problem>,
}

fn mismatch(reason: &'static str, subject: &str) -> Problem {
    Problem::about(ErrorCode::AgentLockMismatch, reason, subject)
}

/// Verify `lock` against `tree` (every managed file of the working tree:
/// path → bytes) with the keys in `ring_`.
pub fn verify_lock(lock: &Lock, ring_: &KeyRing, tree: &BTreeMap<String, Vec<u8>>) -> LockReport {
    let mut report = LockReport::default();
    let mut pinned: BTreeSet<&str> = BTreeSet::new();
    let mut keys: BTreeSet<String> = BTreeSet::new();

    let mut writers: BTreeMap<String, Vec<(&LockPart, &LockFile)>> = BTreeMap::new();
    for part in &lock.parts {
        report.parts += 1;
        let label = format!("{}@{}", part.slug, part.version);
        verify_part(part, &label, ring_, tree, &mut report.problems);
        for f in &part.files {
            writers
                .entry(case_key(&f.path))
                .or_default()
                .push((part, f));
        }
    }
    for group in writers.values() {
        match group.as_slice() {
            [(_, f)] => {
                if f.content.is_some() {
                    report.files += 1;
                    report.problems.push(mismatch("lock_invalid", &f.path));
                    continue;
                }
                check_file(f, tree, &mut pinned, &mut keys, &mut report);
            }
            _ => check_merged(group, tree, &mut pinned, &mut keys, &mut report),
        }
    }
    for f in &lock.custom {
        if f.content.is_some() {
            report.problems.push(mismatch("lock_invalid", &f.path));
        }
        check_file(f, tree, &mut pinned, &mut keys, &mut report);
        // Security review A1, finding 6: a hand-added file nobody signed or
        // scanned is not "verified" while its approval cannot be checked
        // here (A7). Text that runs nothing (plain Markdown) passes.
        let runs = match tree.get(&f.path) {
            Some(bytes) => runs_code(&f.path, bytes),
            // Missing: already `file_missing`.
            None => false,
        };
        if runs {
            report.problems.push(mismatch("custom_unverified", &f.path));
        }
    }
    let mut by_case: BTreeMap<String, &str> = BTreeMap::new();
    for path in tree.keys() {
        if is_managed_path(path) && !pinned.contains(path.as_str()) {
            report.problems.push(mismatch("unmanaged_file", path));
        }
        // Finding 1: two names a case-insensitive file system makes one.
        if let Some(other) = by_case.insert(case_key(path), path) {
            report
                .problems
                .push(mismatch("case_collision", &format!("{other} / {path}")));
        }
    }
    report
}

/// The part's own chain: manifest fields → digest → signature.
fn verify_part(
    part: &LockPart,
    label: &str,
    keys: &KeyRing,
    tree: &BTreeMap<String, Vec<u8>>,
    problems: &mut Vec<Problem>,
) {
    let paths: Vec<String> = part.files.iter().map(|f| f.path.clone()).collect();
    let manifest = match manifest_from_parts(
        &part.slug,
        &part.kind,
        &part.version,
        &part.requires,
        &part.capabilities,
        &paths,
    ) {
        Ok(m) => m,
        Err(mut found) => {
            problems.append(&mut found);
            return;
        }
    };
    let mut hashes = Vec::with_capacity(part.files.len());
    for f in &part.files {
        match unhex32(&f.sha256) {
            Some(h) => hashes.push((f.path.clone(), h)),
            None => {
                problems.push(mismatch("lock_invalid", &f.path));
                return;
            }
        }
    }
    let recomputed = digest(&manifest, &hashes);
    match Digest::parse(&part.digest) {
        None => {
            problems.push(mismatch("lock_invalid", label));
            return;
        }
        Some(d) if d != recomputed => {
            problems.push(Problem::about(
                ErrorCode::PartSignatureInvalid,
                "digest_mismatch",
                label,
            ));
            return;
        }
        Some(_) => {}
    }
    // Only `community` is ever written; an explicit `official` (or any
    // other value) is not what the builder makes.
    let tier = match part.tier.as_deref() {
        None => Tier::Official,
        Some(t) if Tier::parse(t) == Some(Tier::Community) => Tier::Community,
        Some(_) => {
            problems.push(mismatch("lock_invalid", label));
            return;
        }
    };
    if let Err(p) = verify_part_signature(keys, &part.key_id, &recomputed, tier, &part.signature) {
        let what = p.subject.unwrap_or_default();
        problems.push(Problem::new(
            p.code,
            p.reason,
            Some(format!("{label} key {what}")),
        ));
        return;
    }
    problems.append(&mut check_tier(&manifest, tier, &[]));
    // A community part's Markdown is checked again on what the working
    // tree holds (a missing file is already `file_missing`).
    let contents: Vec<(&str, &[u8])> = part
        .files
        .iter()
        .filter_map(|f| tree.get(&f.path).map(|b| (f.path.as_str(), b.as_slice())))
        .collect();
    problems.append(&mut check_tier_content(&manifest, tier, &contents));
}

/// A path several parts write (A7): every writer's text is pinned by its
/// signed SHA-256, and the working-tree file is their merge in slug order
/// (`crate::compile::merge_json`, the builder's own function).
fn check_merged<'a>(
    group: &[(&'a LockPart, &'a LockFile)],
    tree: &BTreeMap<String, Vec<u8>>,
    pinned: &mut BTreeSet<&'a str>,
    keys: &mut BTreeSet<String>,
    report: &mut LockReport,
) {
    report.files += group.len();
    let Some((_, first)) = group.first() else {
        return;
    };
    let path = first.path.as_str();
    let mut slugs = BTreeSet::new();
    let distinct = group.iter().all(|(p, _)| slugs.insert(p.slug.as_str()));
    if !distinct
        || group.iter().any(|(_, f)| f.path != path)
        || !crate::compile::is_merged_path(path)
    {
        report.problems.push(mismatch("duplicate_path", path));
        return;
    }
    if let Err(reason) = check_install_path(path) {
        report
            .problems
            .push(Problem::about(ErrorCode::PartManifestInvalid, reason, path));
        return;
    }
    if !keys.insert(case_key(path)) || !pinned.insert(path) {
        report.problems.push(mismatch("duplicate_path", path));
        return;
    }
    let mut sources: Vec<(&str, &[u8])> = Vec::with_capacity(group.len());
    for (part, f) in group {
        let (Some(text), Some(expected)) = (f.content.as_deref(), unhex32(&f.sha256)) else {
            report.problems.push(mismatch("lock_invalid", path));
            return;
        };
        if sha256(text.as_bytes()) != expected {
            // The text is not what the part's signed digest pins.
            report.problems.push(Problem::about(
                ErrorCode::PartSignatureInvalid,
                "merge_source_mismatch",
                &format!("{path} ({})", part.slug),
            ));
            return;
        }
        sources.push((part.slug.as_str(), text.as_bytes()));
    }
    sources.sort_by(|a, b| a.0.cmp(b.0));
    let Ok(expected) = crate::compile::merge_json(path, &sources) else {
        report.problems.push(mismatch("lock_invalid", path));
        return;
    };
    match tree.get(path) {
        None => report.problems.push(mismatch("file_missing", path)),
        Some(bytes) if *bytes != expected => {
            report.problems.push(mismatch("file_changed", path));
        }
        Some(_) => {}
    }
}

fn check_file<'a>(
    f: &'a LockFile,
    tree: &BTreeMap<String, Vec<u8>>,
    pinned: &mut BTreeSet<&'a str>,
    keys: &mut BTreeSet<String>,
    report: &mut LockReport,
) {
    report.files += 1;
    if let Err(reason) = check_install_path(&f.path) {
        report.problems.push(Problem::about(
            ErrorCode::PartManifestInvalid,
            reason,
            &f.path,
        ));
        return;
    }
    if !keys.insert(case_key(&f.path)) || !pinned.insert(f.path.as_str()) {
        report.problems.push(mismatch("duplicate_path", &f.path));
        return;
    }
    let Some(expected) = unhex32(&f.sha256) else {
        report.problems.push(mismatch("lock_invalid", &f.path));
        return;
    };
    match tree.get(&f.path) {
        None => report.problems.push(mismatch("file_missing", &f.path)),
        Some(bytes) if sha256(bytes) != expected => {
            report.problems.push(mismatch("file_changed", &f.path));
        }
        Some(_) => {}
    }
}
