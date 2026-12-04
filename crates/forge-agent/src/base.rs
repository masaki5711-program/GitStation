//! Bases (plan 16 §10.2, ADR-0032 Amendment 2026-12-04): a part of kind
//! `base` names one adapter, a default part set (`slug@range` each) and
//! slots whose part may be replaced; it installs no file of its own.
//!
//! ```toml
//! slug = "claude-code-v2-standard"
//! kind = "base"
//! version = "1.0.0"
//! adapter = "claude-code-v2@^2"
//! parts = ["tdd-guide@^1", "rust-reviewer@^1"]
//!
//! [[slots]]
//! name = "reviewer"          # a plain slug, unique in the base
//! kind = "agent"             # what a replacement must be
//! default = "rust-reviewer"  # one of `parts` (optional)
//! optional = false           # whether the slot may stay empty
//! ```
//!
//! [`resolve_base`] turns a signed base, the person's slot overrides and
//! added parts into a selection of published versions (the newest version
//! in each range), and [`compile_from_base`] builds it with
//! [`crate::compile`] — the same verification and the same bytes.

use std::collections::{BTreeMap, BTreeSet};

use forge_errors::ErrorCode;
use serde::Deserialize;

use crate::manifest::invalid;
use crate::semver::{split_require, Version};
use crate::slug::{valid_require, valid_slug};
use crate::{
    check_tier, compile, digest, verify_part_signature, CompileInput, Compiled, CustomFile, Digest,
    KeyRing, Kind, Manifest, Problem, SourcePart, Tier,
};

/// Most default parts in one base.
pub const MAX_BASE_PARTS: usize = 64;
/// Most slots in one base.
pub const MAX_BASE_SLOTS: usize = 32;

/// One `[[slots]]` entry as written in `part.toml`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SlotDecl {
    pub name: String,
    pub kind: String,
    #[serde(default)]
    pub default: Option<String>,
    #[serde(default)]
    pub optional: bool,
}

/// A checked slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Slot {
    pub name: String,
    pub kind: Kind,
    /// The slug of one of the base's `parts`.
    pub default: Option<String>,
    pub optional: bool,
}

/// A base's own fields, checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseSpec {
    /// `slug@range` of the adapter part.
    pub adapter: String,
    /// `slug@range` each, sorted and unique.
    pub parts: Vec<String>,
    /// Sorted by name.
    pub slots: Vec<Slot>,
}

fn slug_of(require: &str) -> &str {
    crate::slug::split_slug_range(require).0
}

/// Lint a base's fields (module docs); every problem, or the spec.
pub(crate) fn lint_base(
    adapter: Option<&str>,
    parts: &[String],
    slots: &[SlotDecl],
) -> Result<BaseSpec, Vec<Problem>> {
    let mut problems = Vec::new();
    let adapter = adapter.unwrap_or_default();
    if adapter.is_empty() {
        problems.push(invalid("base_adapter_missing", None));
    } else if !valid_require(adapter) {
        problems.push(invalid(
            "require_invalid",
            Some(adapter.chars().take(140).collect()),
        ));
    }
    if parts.len() > MAX_BASE_PARTS {
        problems.push(invalid("too_many_parts", Some(parts.len().to_string())));
    }
    let mut slugs = BTreeSet::from([slug_of(adapter)]);
    for p in parts {
        if !valid_require(p) {
            problems.push(invalid(
                "require_invalid",
                Some(p.chars().take(140).collect()),
            ));
        } else if !slugs.insert(slug_of(p)) {
            problems.push(invalid("base_duplicate_part", Some(p.clone())));
        }
    }
    if slots.len() > MAX_BASE_SLOTS {
        problems.push(invalid("too_many_slots", Some(slots.len().to_string())));
    }
    let mut names = BTreeSet::new();
    let mut defaults = BTreeSet::new();
    let mut checked = Vec::with_capacity(slots.len());
    for s in slots {
        if !valid_slug(&s.name) || !names.insert(s.name.as_str()) {
            problems.push(invalid(
                "slot_name_invalid",
                Some(s.name.chars().take(80).collect()),
            ));
        }
        // A slot holds an ordinary part: never the adapter or another base.
        let kind = Kind::parse(&s.kind).filter(|k| !matches!(k, Kind::Adapter | Kind::Base));
        if kind.is_none() {
            problems.push(invalid(
                "slot_kind_invalid",
                Some(s.kind.chars().take(40).collect()),
            ));
        }
        if let Some(d) = &s.default {
            let in_parts = d != slug_of(adapter) && slugs.contains(d.as_str());
            if !in_parts {
                problems.push(invalid("slot_default_not_in_base", Some(d.clone())));
            } else if !defaults.insert(d.as_str()) {
                problems.push(invalid("slot_default_shared", Some(d.clone())));
            }
        }
        if let Some(kind) = kind {
            checked.push(Slot {
                name: s.name.clone(),
                kind,
                default: s.default.clone(),
                optional: s.optional,
            });
        }
    }
    if !problems.is_empty() {
        return Err(problems);
    }
    let mut parts = parts.to_vec();
    parts.sort();
    checked.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(BaseSpec {
        adapter: adapter.to_owned(),
        parts,
        slots: checked,
    })
}

/// A published, signed base version (from the database).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseSource {
    pub slug: String,
    pub version: String,
    pub spec: BaseSpec,
    /// `sha256:<hex>`, as published.
    pub digest: String,
    pub key_id: String,
    pub signature: String,
    pub tier: Tier,
}

/// A build from a base.
#[derive(Debug, Clone, Copy)]
pub struct BaseBuild<'a> {
    pub project_id: i64,
    pub base: &'a BaseSource,
    /// Slot name → the replacement (`slug` or `slug@range`), or `None` to
    /// leave an optional slot empty.
    pub overrides: &'a BTreeMap<String, Option<String>>,
    /// Parts added beyond the base (`slug` or `slug@range`).
    pub additions: &'a [String],
    /// The published, not revoked versions to choose from, in any order.
    pub available: &'a [SourcePart],
    pub custom: &'a [CustomFile],
    pub keys: &'a KeyRing,
}

fn unresolved(reason: &'static str, subject: impl Into<String>) -> Problem {
    Problem::new(ErrorCode::SelectionUnresolved, reason, Some(subject.into()))
}

/// The base's own chain: fields → digest → signature (tier included) →
/// the tier's rules.
fn verify_base(base: &BaseSource, keys: &KeyRing) -> Result<(), Vec<Problem>> {
    let label = format!("{}@{}", base.slug, base.version);
    let decls: Vec<SlotDecl> = base
        .spec
        .slots
        .iter()
        .map(|s| SlotDecl {
            name: s.name.clone(),
            kind: s.kind.as_str().to_owned(),
            default: s.default.clone(),
            optional: s.optional,
        })
        .collect();
    let spec = lint_base(Some(&base.spec.adapter), &base.spec.parts, &decls)?;
    if !crate::slug::valid_part_slug(&base.slug) || Version::parse(&base.version).is_none() {
        return Err(vec![invalid("slug_invalid", Some(label))]);
    }
    let manifest = Manifest {
        slug: base.slug.clone(),
        kind: Kind::Base,
        version: base.version.clone(),
        requires: Vec::new(),
        capabilities: BTreeSet::new(),
        files: Vec::new(),
        base: Some(spec),
    };
    let recomputed = digest(&manifest, &[]);
    if Digest::parse(&base.digest) != Some(recomputed) {
        return Err(vec![Problem::about(
            ErrorCode::PartSignatureInvalid,
            "digest_mismatch",
            &label,
        )]);
    }
    verify_part_signature(keys, &base.key_id, &recomputed, base.tier, &base.signature).map_err(
        |p| {
            let what = p.subject.unwrap_or_default();
            vec![Problem::new(
                p.code,
                p.reason,
                Some(format!("{label} key {what}")),
            )]
        },
    )?;
    let tier = check_tier(&manifest, base.tier, &[]);
    if tier.is_empty() {
        Ok(())
    } else {
        Err(tier)
    }
}

/// What one selected slug is wanted as.
struct Want<'a> {
    require: &'a str,
    selected_by: &'static str,
    reason: String,
    slot_kind: Option<Kind>,
}

/// Add one wanted slug; a slug wanted twice is `duplicate_part`.
fn want<'a>(wants: &mut BTreeMap<&'a str, Want<'a>>, problems: &mut Vec<Problem>, w: Want<'a>) {
    let require = w.require;
    if wants.insert(slug_of(require), w).is_some() {
        problems.push(unresolved("duplicate_part", require));
    }
}

/// The newest available version of `require`'s slug in its range.
fn pick<'a>(available: &'a [SourcePart], require: &str) -> Result<&'a SourcePart, Problem> {
    let Some((slug, range)) = split_require(require) else {
        return Err(unresolved("require_invalid", require));
    };
    let mut best: Option<(Version, &SourcePart)> = None;
    for p in available.iter().filter(|p| p.slug == slug) {
        let Some(v) = Version::parse(&p.version).filter(|v| range.matches(v)) else {
            continue;
        };
        match &best {
            Some((b, _)) if *b == v => return Err(unresolved("duplicate_part", require)),
            Some((b, _)) if *b > v => {}
            Some(_) | None => best = Some((v, p)),
        }
    }
    best.map(|(_, p)| p)
        .ok_or_else(|| unresolved("part_not_found", require))
}

/// The selection of a build from a base (module docs): the base verified,
/// each slug resolved to its newest version in range, sorted by slug.
pub fn resolve_base(build: &BaseBuild<'_>) -> Result<Vec<SourcePart>, Vec<Problem>> {
    verify_base(build.base, build.keys)?;
    let spec = &build.base.spec;
    let from_base = format!("base {}@{}", build.base.slug, build.base.version);
    let mut problems = Vec::new();
    let mut wants: BTreeMap<&str, Want<'_>> = BTreeMap::new();
    let base_want = |require| Want {
        require,
        selected_by: "base",
        reason: from_base.clone(), // clone: each part owns its reason
        slot_kind: None,
    };
    want(&mut wants, &mut problems, base_want(spec.adapter.as_str()));
    let replaced: BTreeSet<&str> = spec
        .slots
        .iter()
        .filter(|s| build.overrides.contains_key(&s.name))
        .filter_map(|s| s.default.as_deref())
        .collect();
    for p in spec.parts.iter().filter(|p| !replaced.contains(slug_of(p))) {
        want(&mut wants, &mut problems, base_want(p.as_str()));
    }
    for name in build.overrides.keys() {
        if !spec.slots.iter().any(|s| &s.name == name) {
            problems.push(unresolved("slot_unknown", name.as_str()));
        }
    }
    for s in &spec.slots {
        match build.overrides.get(&s.name) {
            Some(Some(require)) => {
                let w = Want {
                    require: require.as_str(),
                    selected_by: "user",
                    reason: format!("slot {}", s.name),
                    slot_kind: Some(s.kind),
                };
                want(&mut wants, &mut problems, w);
            }
            Some(None) if s.optional => {}
            None if s.default.is_some() || s.optional => {}
            Some(None) | None => problems.push(unresolved("slot_unresolved", s.name.as_str())),
        }
    }
    for require in build.additions {
        let w = Want {
            require: require.as_str(),
            selected_by: "user",
            reason: "added".to_owned(),
            slot_kind: None,
        };
        want(&mut wants, &mut problems, w);
    }
    let mut selection = Vec::with_capacity(wants.len());
    for want in wants.values() {
        match pick(build.available, want.require) {
            Ok(p)
                if want
                    .slot_kind
                    .is_some_and(|k| Kind::parse(&p.kind) != Some(k)) =>
            {
                problems.push(unresolved("slot_kind_mismatch", want.reason.as_str()));
            }
            Ok(p) => selection.push(SourcePart {
                selected_by: want.selected_by.to_owned(),
                reason: Some(want.reason.clone()), // clone: each part owns its reason
                ..p.clone()                        // clone: the selection owns its parts
            }),
            Err(p) => problems.push(p),
        }
    }
    if problems.is_empty() {
        Ok(selection)
    } else {
        Err(problems)
    }
}

/// Build the configuration of a base plus the person's choices: the
/// selection of [`resolve_base`], compiled by [`compile`].
pub fn compile_from_base(build: &BaseBuild<'_>) -> Result<Compiled, Vec<Problem>> {
    let parts = resolve_base(build)?;
    compile(&CompileInput {
        project_id: build.project_id,
        parts: &parts,
        custom: build.custom,
        keys: build.keys,
    })
}
