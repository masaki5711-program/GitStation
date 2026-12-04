//! `part.toml` and the part directory (plan 16 §2.1, ADR-0032 §2).
//!
//! ```toml
//! slug = "format-on-save"
//! kind = "hook"                 # skill agent rule hook command mcp adapter base
//! version = "1.2.3"             # semver
//! requires = ["node-runtime@^1"]
//! capabilities = ["exec"]       # exec network permissions
//! files = [".claude/hooks/format-on-save.js", ".claude/settings.json"]
//! ```
//!
//! The directory holds `part.toml` and exactly the files it lists, each at
//! its install path. Unknown keys are refused (nothing is silently ignored).
//! A `base` part (plan 16 §10) lists no files: its `adapter`, `parts` and
//! `[[slots]]` are checked by [`crate::base`].

use std::collections::{BTreeMap, BTreeSet};

use forge_errors::ErrorCode;
use serde::Deserialize;

use crate::base::{lint_base, BaseSpec, SlotDecl};
pub(crate) use crate::semver::valid_semver;
use crate::slug::{valid_part_slug, valid_require};
use crate::{check_install_path, sha256, Capability, Digest, Kind, Problem};

/// The manifest's file name at the root of a part directory.
pub const MANIFEST: &str = "part.toml";
/// Most files in one part version, `part.toml` included (plan 16 §3).
pub const MAX_PART_FILES: usize = 200;
/// Most bytes in one part version, `part.toml` included (plan 16 §3).
pub const MAX_PART_BYTES: usize = 1024 * 1024;

const MAX_REQUIRES: usize = 32;

/// A checked `part.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    pub slug: String,
    pub kind: Kind,
    pub version: String,
    /// `slug@range` strings, sorted and unique (resolved by the builder).
    pub requires: Vec<String>,
    pub capabilities: BTreeSet<Capability>,
    /// The install paths, sorted and unique (none for a base).
    pub files: Vec<String>,
    /// A base's adapter, default parts and slots; `Some` exactly when
    /// `kind` is [`Kind::Base`].
    pub base: Option<BaseSpec>,
}

/// What an entry of the part directory is; only regular files are allowed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Symlink,
    Other,
}

/// One entry of a part directory as the caller read it: the path relative
/// to the part's root, `/`-separated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    pub path: String,
    pub kind: EntryKind,
    pub content: Vec<u8>,
}

impl TreeEntry {
    pub fn file(path: &str, content: impl Into<Vec<u8>>) -> Self {
        Self {
            path: path.to_owned(),
            kind: EntryKind::File,
            content: content.into(),
        }
    }
}

/// One installed file of a part.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartFile {
    pub path: String,
    pub sha256: [u8; 32],
    pub content: Vec<u8>,
}

/// A part that passed the lint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Part {
    pub manifest: Manifest,
    /// Sorted by path.
    pub files: Vec<PartFile>,
    pub digest: Digest,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawManifest {
    slug: String,
    kind: String,
    version: String,
    #[serde(default)]
    requires: Vec<String>,
    #[serde(default)]
    capabilities: Vec<String>,
    #[serde(default)]
    files: Vec<String>,
    #[serde(default)]
    adapter: Option<String>,
    #[serde(default)]
    parts: Option<Vec<String>>,
    #[serde(default)]
    slots: Option<Vec<SlotDecl>>,
}

pub(crate) fn invalid(reason: &'static str, subject: Option<String>) -> Problem {
    Problem::new(ErrorCode::PartManifestInvalid, reason, subject)
}

/// Check a part directory and build the [`Part`]; every problem found, or
/// the part with its digest.
pub fn parse_part(entries: &[TreeEntry]) -> Result<Part, Vec<Problem>> {
    let mut problems = Vec::new();
    if entries.len() > MAX_PART_FILES {
        problems.push(invalid("too_many_files", Some(entries.len().to_string())));
        return Err(problems);
    }
    let total: usize = entries.iter().map(|e| e.content.len()).sum();
    if total > MAX_PART_BYTES {
        problems.push(invalid("too_large", Some(total.to_string())));
        return Err(problems);
    }
    let mut by_path: BTreeMap<&str, &TreeEntry> = BTreeMap::new();
    let mut case_keys = BTreeSet::new();
    for e in entries {
        // Two names one file system may take for one file (finding 1).
        if !case_keys.insert(crate::path::case_key(&e.path)) {
            problems.push(invalid("duplicate_file", Some(e.path.clone())));
            continue;
        }
        if e.kind != EntryKind::File {
            problems.push(invalid("not_a_regular_file", Some(e.path.clone())));
            continue;
        }
        if by_path.insert(e.path.as_str(), e).is_some() {
            problems.push(invalid("duplicate_file", Some(e.path.clone())));
        }
    }
    let Some(manifest_entry) = by_path.remove(MANIFEST) else {
        problems.push(invalid("manifest_missing", None));
        return Err(problems);
    };
    let manifest = match parse_manifest(&manifest_entry.content) {
        Ok(m) => m,
        Err(mut more) => {
            problems.append(&mut more);
            return Err(problems);
        }
    };
    let mut files = Vec::with_capacity(manifest.files.len());
    for path in &manifest.files {
        match by_path.remove(path.as_str()) {
            Some(e) => files.push(PartFile {
                path: path.clone(),
                sha256: sha256(&e.content),
                content: e.content.clone(),
            }),
            None => problems.push(invalid("file_missing", Some(path.clone()))),
        }
    }
    for extra in by_path.keys() {
        problems.push(invalid("file_not_declared", Some((*extra).to_owned())));
    }
    if !problems.is_empty() {
        return Err(problems);
    }
    let hashes: Vec<(String, [u8; 32])> =
        files.iter().map(|f| (f.path.clone(), f.sha256)).collect();
    let digest = crate::digest(&manifest, &hashes);
    Ok(Part {
        manifest,
        files,
        digest,
    })
}

/// Parse and lint `part.toml` alone.
pub(crate) fn parse_manifest(bytes: &[u8]) -> Result<Manifest, Vec<Problem>> {
    let text = std::str::from_utf8(bytes).map_err(|_| vec![invalid("manifest_not_utf8", None)])?;
    let raw: RawManifest = toml::from_str(text).map_err(|e| {
        // The parser's message names the key or line, never other content.
        vec![invalid(
            "manifest_syntax",
            Some(e.message().chars().take(200).collect()),
        )]
    })?;
    if raw.kind != Kind::Base.as_str() {
        if raw.adapter.is_some() || raw.parts.is_some() || raw.slots.is_some() {
            return Err(vec![invalid("base_fields_outside_base", None)]);
        }
        return manifest_from_parts(
            &raw.slug,
            &raw.kind,
            &raw.version,
            &raw.requires,
            &raw.capabilities,
            &raw.files,
        );
    }
    let spec = lint_base(
        raw.adapter.as_deref(),
        raw.parts.as_deref().unwrap_or_default(),
        raw.slots.as_deref().unwrap_or_default(),
    );
    let fields = lint_fields(
        &raw.slug,
        &raw.kind,
        &raw.version,
        &raw.requires,
        &raw.capabilities,
        &raw.files,
    );
    match (fields, spec) {
        (Ok(m), Ok(spec)) => Ok(Manifest {
            base: Some(spec),
            ..m
        }),
        (Ok(_), Err(p)) | (Err(p), Ok(_)) => Err(p),
        (Err(mut a), Err(mut b)) => {
            a.append(&mut b);
            Err(a)
        }
    }
}

/// The manifest lint, shared with the lock and the builder (whose part
/// entries carry the same fields). A base installs nothing, so it is never
/// one of them (`base_not_installable`).
pub(crate) fn manifest_from_parts(
    slug: &str,
    kind: &str,
    version: &str,
    requires: &[String],
    capabilities: &[String],
    files: &[String],
) -> Result<Manifest, Vec<Problem>> {
    if kind == Kind::Base.as_str() {
        return Err(vec![invalid(
            "base_not_installable",
            Some(slug.chars().take(140).collect()),
        )]);
    }
    lint_fields(slug, kind, version, requires, capabilities, files)
}

/// Every kind's fields (a base's own ones: [`lint_base`]).
fn lint_fields(
    slug: &str,
    kind: &str,
    version: &str,
    requires: &[String],
    capabilities: &[String],
    files: &[String],
) -> Result<Manifest, Vec<Problem>> {
    let mut problems = Vec::new();
    if !valid_part_slug(slug) {
        problems.push(invalid(
            "slug_invalid",
            Some(slug.chars().take(80).collect()),
        ));
    }
    let kind_parsed = Kind::parse(kind);
    if kind_parsed.is_none() {
        problems.push(invalid(
            "kind_unknown",
            Some(kind.chars().take(40).collect()),
        ));
    }
    if !valid_semver(version) {
        problems.push(invalid(
            "version_invalid",
            Some(version.chars().take(80).collect()),
        ));
    }
    if requires.len() > MAX_REQUIRES {
        problems.push(invalid("too_many_requires", None));
    }
    for r in requires {
        if !valid_require(r) {
            problems.push(invalid(
                "require_invalid",
                Some(r.chars().take(80).collect()),
            ));
        }
    }
    let mut caps = BTreeSet::new();
    for c in capabilities {
        match Capability::parse(c) {
            Some(cap) => {
                caps.insert(cap);
            }
            None => problems.push(invalid(
                "capability_unknown",
                Some(c.chars().take(40).collect()),
            )),
        }
    }
    if kind_parsed == Some(Kind::Base) {
        // A base references parts; it holds nothing of its own.
        for (field, reason) in [
            (files.is_empty(), "base_has_files"),
            (capabilities.is_empty(), "base_has_capabilities"),
            (requires.is_empty(), "base_has_requires"),
        ] {
            if !field {
                problems.push(invalid(reason, None));
            }
        }
    } else if files.is_empty() {
        problems.push(invalid("no_files", None));
    }
    let mut seen = BTreeSet::new();
    let mut case_keys = BTreeSet::new();
    for f in files {
        if let Err(reason) = check_install_path(f) {
            problems.push(invalid(reason, Some(f.chars().take(260).collect())));
        } else if !case_keys.insert(crate::path::case_key(f)) {
            problems.push(invalid("duplicate_file", Some(f.clone())));
        } else {
            seen.insert(f.clone());
        }
        if f == ".mcp.json" && kind_parsed != Some(Kind::Mcp) {
            problems.push(invalid("mcp_file_outside_mcp_part", Some(f.clone())));
        }
        if f.starts_with(".claude/hooks/") && !hook_file_allowed(f) {
            problems.push(invalid("hook_not_node", Some(f.clone())));
        }
    }
    let Some(kind) = kind_parsed else {
        return Err(problems);
    };
    if !problems.is_empty() {
        return Err(problems);
    }
    let mut requires: Vec<String> = requires.to_vec();
    requires.sort();
    requires.dedup();
    Ok(Manifest {
        slug: slug.to_owned(),
        kind,
        version: version.to_owned(),
        requires,
        capabilities: caps,
        files: seen.into_iter().collect(),
        base: None,
    })
}

/// Hooks are Node.js (plan 09 §3.1): scripts under `.claude/hooks/` are
/// `.js` / `.cjs` / `.mjs`; data and docs beside them are `.json` / `.md`.
fn hook_file_allowed(path: &str) -> bool {
    let key = crate::case_key(path);
    [".js", ".cjs", ".mjs", ".json", ".md"]
        .iter()
        .any(|ext| key.ends_with(ext))
}
