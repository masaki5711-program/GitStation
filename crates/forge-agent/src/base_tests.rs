#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // tests may fail loudly
// Tests sign with a synthetic seed (clippy.toml).
#![allow(clippy::disallowed_methods)]

//! Plan 16 ﾂｧ10 B1 (ADR-0032 Amendment 2026-12-04): base parts, publish
//! tiers in the signed statement, community limits, compile from a base
//! plus overrides, the export listing.

use std::collections::BTreeMap;

use forge_errors::ErrorCode;

use crate::*;

pub(crate) const SEED: [u8; 32] = [9u8; 32];

pub(crate) fn keys() -> KeyRing {
    let public = public_key_from_seed(&SEED).unwrap();
    KeyRing::parse(format!(r#"{{"keys":[{{"kid":"1","public_key":"{public}"}}]}}"#).as_bytes())
        .unwrap()
}

pub(crate) fn reasons(problems: &[Problem]) -> Vec<(&'static str, &'static str)> {
    problems.iter().map(|p| (p.code.id(), p.reason)).collect()
}

fn list(items: &[&str]) -> String {
    items
        .iter()
        .map(|i| format!("\"{i}\""))
        .collect::<Vec<_>>()
        .join(", ")
}

/// A part directory: `part.toml` and its files.
pub(crate) fn tree(manifest: &str, files: &[(&str, &str)]) -> Vec<TreeEntry> {
    let mut entries = vec![TreeEntry::file(MANIFEST, manifest)];
    for (p, c) in files {
        entries.push(TreeEntry::file(p, *c));
    }
    entries
}

/// A signed part version as the database holds it.
pub(crate) fn signed(
    slug: &str,
    kind: &str,
    version: &str,
    caps: &[&str],
    files: &[(&str, &str)],
    tier: Tier,
) -> SourcePart {
    let paths: Vec<&str> = files.iter().map(|(p, _)| *p).collect();
    let manifest = format!(
        "slug = \"{slug}\"\nkind = \"{kind}\"\nversion = \"{version}\"\ncapabilities = [{}]\nfiles = [{}]\n",
        list(caps),
        list(&paths)
    );
    let parsed = parse_part(&tree(&manifest, files)).unwrap();
    SourcePart {
        slug: slug.to_owned(),
        kind: kind.to_owned(),
        version: version.to_owned(),
        requires: Vec::new(),
        capabilities: caps.iter().map(|c| (*c).to_owned()).collect(),
        digest: parsed.digest.to_string(),
        key_id: "1".to_owned(),
        signature: sign_part(&SEED, &parsed.digest, tier).unwrap(),
        files: files
            .iter()
            .map(|(p, c)| ((*p).to_owned(), c.as_bytes().to_vec()))
            .collect(),
        selected_by: "user".to_owned(),
        reason: None,
        tier,
    }
}

const BASE_TOML: &str = r#"slug = "standard"
kind = "base"
version = "1.0.0"
adapter = "claude-code@^2"
parts = ["reviewer@^1", "style@^1"]

[[slots]]
name = "reviewer"
kind = "agent"
default = "reviewer"

[[slots]]
name = "extra-rule"
kind = "rule"
optional = true
"#;

fn base_source(toml: &str, tier: Tier) -> BaseSource {
    let part = parse_part(&tree(toml, &[])).unwrap();
    BaseSource {
        slug: part.manifest.slug.clone(),
        version: part.manifest.version.clone(),
        spec: part.manifest.base.clone().unwrap(),
        digest: part.digest.to_string(),
        key_id: "1".to_owned(),
        signature: sign_part(&SEED, &part.digest, tier).unwrap(),
        tier,
    }
}

/// The published versions the builder may pick from.
pub(crate) fn catalog() -> Vec<SourcePart> {
    let o = Tier::Official;
    vec![
        signed(
            "claude-code",
            "adapter",
            "2.1.0",
            &[],
            &[("CLAUDE.md", "# project\n")],
            o,
        ),
        signed(
            "reviewer",
            "agent",
            "1.0.0",
            &[],
            &[(".claude/agents/reviewer.md", "old\n")],
            o,
        ),
        signed(
            "reviewer",
            "agent",
            "1.2.0",
            &[],
            &[(".claude/agents/reviewer.md", "review\n")],
            o,
        ),
        signed(
            "style",
            "rule",
            "1.0.0",
            &[],
            &[(".claude/rules/style.md", "style\n")],
            o,
        ),
        signed(
            "@alice/strict-reviewer",
            "agent",
            "0.3.0",
            &[],
            &[(".claude/agents/strict-reviewer.md", "strict\n")],
            Tier::Community,
        ),
        signed(
            "naming",
            "rule",
            "1.0.0",
            &[],
            &[(".claude/rules/naming.md", "naming\n")],
            o,
        ),
    ]
}

fn build<'a>(
    base: &'a BaseSource,
    overrides: &'a BTreeMap<String, Option<String>>,
    additions: &'a [String],
    available: &'a [SourcePart],
    keys: &'a KeyRing,
) -> BaseBuild<'a> {
    BaseBuild {
        project_id: 7,
        base,
        overrides,
        additions,
        available,
        custom: &[],
        keys,
    }
}

#[test]
fn base_manifest_rejects_files() {
    // A base references parts; it never installs a file of its own.
    let with_files = BASE_TOML.replacen(
        "parts = [",
        "files = [\".claude/rules/x.md\"]\nparts = [",
        1,
    );
    let err = parse_part(&tree(&with_files, &[(".claude/rules/x.md", "x\n")])).unwrap_err();
    assert!(reasons(&err).contains(&("FG-AGENT-0001", "base_has_files")));

    let with_caps = BASE_TOML.replacen("parts = [", "capabilities = [\"exec\"]\nparts = [", 1);
    let err = parse_part(&tree(&with_caps, &[])).unwrap_err();
    assert!(reasons(&err).contains(&("FG-AGENT-0001", "base_has_capabilities")));

    // The base's fields belong to a base only.
    let skill = "slug = \"s\"\nkind = \"skill\"\nversion = \"1.0.0\"\nadapter = \"claude-code\"\nfiles = [\".claude/skills/s/SKILL.md\"]\n";
    let err = parse_part(&tree(skill, &[(".claude/skills/s/SKILL.md", "s\n")])).unwrap_err();
    assert!(reasons(&err).contains(&("FG-AGENT-0001", "base_fields_outside_base")));

    // A slot's default is one of the base's parts.
    let stray = BASE_TOML.replace("default = \"reviewer\"", "default = \"other\"");
    let err = parse_part(&tree(&stray, &[])).unwrap_err();
    assert!(reasons(&err).contains(&("FG-AGENT-0001", "slot_default_not_in_base")));

    // The valid base parses with no files, and its fields are in the digest.
    let ok = parse_part(&tree(BASE_TOML, &[])).unwrap();
    assert_eq!(ok.manifest.kind, Kind::Base);
    assert!(ok.files.is_empty());
    let spec = ok.manifest.base.clone().unwrap();
    assert_eq!(spec.adapter, "claude-code@^2");
    assert_eq!(spec.slots.len(), 2);
    let other = parse_part(&tree(&BASE_TOML.replace("style@^1", "style@^2"), &[])).unwrap();
    assert_ne!(ok.digest, other.digest);
    let reordered = BASE_TOML.replace(
        "parts = [\"reviewer@^1\", \"style@^1\"]",
        "parts = [\"style@^1\", \"reviewer@^1\"]",
    );
    assert_eq!(
        parse_part(&tree(&reordered, &[])).unwrap().digest,
        ok.digest
    );
}

#[test]
fn base_slot_unresolved_is_selection_error() {
    let keys = keys();
    let available = catalog();
    let required = BASE_TOML.replace("optional = true", "optional = false");
    let base = base_source(&required, Tier::Official);
    let none = BTreeMap::new();
    let err = resolve_base(&build(&base, &none, &[], &available, &keys)).unwrap_err();
    assert_eq!(err[0].code, ErrorCode::SelectionUnresolved);
    assert!(err
        .iter()
        .any(|p| p.reason == "slot_unresolved" && p.subject.as_deref() == Some("extra-rule")));

    // Emptying a required slot is the same.
    let base = base_source(BASE_TOML, Tier::Official);
    let empty: BTreeMap<String, Option<String>> = [("reviewer".to_owned(), None)].into();
    let err = resolve_base(&build(&base, &empty, &[], &available, &keys)).unwrap_err();
    assert!(reasons(&err).contains(&("FG-AGENT-0008", "slot_unresolved")));

    // A slot the base does not have, and a part of another kind.
    let unknown: BTreeMap<String, Option<String>> =
        [("nope".to_owned(), Some("naming".to_owned()))].into();
    let err = resolve_base(&build(&base, &unknown, &[], &available, &keys)).unwrap_err();
    assert!(reasons(&err).contains(&("FG-AGENT-0008", "slot_unknown")));
    let wrong: BTreeMap<String, Option<String>> =
        [("reviewer".to_owned(), Some("naming".to_owned()))].into();
    let err = resolve_base(&build(&base, &wrong, &[], &available, &keys)).unwrap_err();
    assert!(reasons(&err).contains(&("FG-AGENT-0008", "slot_kind_mismatch")));

    // A tampered base (a default part changed after signing) is refused.
    let mut tampered = base_source(BASE_TOML, Tier::Official);
    tampered.spec.parts = vec!["reviewer@^1".to_owned()];
    let err = resolve_base(&build(&tampered, &none, &[], &available, &keys)).unwrap_err();
    assert!(reasons(&err).contains(&("FG-AGENT-0002", "digest_mismatch")));
}

#[test]
fn compile_from_base_plus_overrides_is_deterministic() {
    let keys = keys();
    let base = base_source(BASE_TOML, Tier::Official);
    let overrides: BTreeMap<String, Option<String>> = [
        (
            "reviewer".to_owned(),
            Some("@alice/strict-reviewer@^0.3".to_owned()),
        ),
        ("extra-rule".to_owned(), Some("naming".to_owned())),
    ]
    .into();
    let available = catalog();
    let first = compile_from_base(&build(&base, &overrides, &[], &available, &keys)).unwrap();

    // Any order of the catalog gives the same bytes.
    let mut reversed = available.clone();
    reversed.reverse();
    let again = compile_from_base(&build(&base, &overrides, &[], &reversed, &keys)).unwrap();
    assert_eq!(first, again);

    // The slot's default is replaced, the newest matching versions picked.
    let paths: Vec<&str> = first.files.keys().map(String::as_str).collect();
    assert_eq!(
        paths,
        [
            ".claude/agents/strict-reviewer.md",
            ".claude/rules/naming.md",
            ".claude/rules/style.md",
            "CLAUDE.md"
        ]
    );
    let lock = Lock::parse(&first.lock).unwrap();
    let picked: Vec<(&str, &str, Option<&str>)> = lock
        .parts
        .iter()
        .map(|p| (p.slug.as_str(), p.version.as_str(), p.tier.as_deref()))
        .collect();
    assert_eq!(
        picked,
        [
            ("@alice/strict-reviewer", "0.3.0", Some("community")),
            ("claude-code", "2.1.0", None),
            ("naming", "1.0.0", None),
            ("style", "1.0.0", None),
        ]
    );

    // Without overrides the defaults are used (the newest `reviewer@^1`).
    let none = BTreeMap::new();
    let defaults = resolve_base(&build(&base, &none, &[], &available, &keys)).unwrap();
    let chosen: Vec<(&str, &str, &str)> = defaults
        .iter()
        .map(|p| (p.slug.as_str(), p.version.as_str(), p.selected_by.as_str()))
        .collect();
    assert_eq!(
        chosen,
        [
            ("claude-code", "2.1.0", "base"),
            ("reviewer", "1.2.0", "base"),
            ("style", "1.0.0", "base"),
        ]
    );
}

#[test]
fn export_listing_matches_lock() {
    let keys = keys();
    let base = base_source(BASE_TOML, Tier::Official);
    let available = catalog();
    let none = BTreeMap::new();
    let additions = vec!["naming@^1".to_owned()];
    let compiled = compile_from_base(&build(&base, &none, &additions, &available, &keys)).unwrap();
    let listing = export_listing(&compiled);

    // Every file the build writes, the lock included, sorted by path.
    let paths: Vec<&str> = listing.iter().map(|e| e.path.as_str()).collect();
    let written = compiled.written();
    let expected: Vec<&str> = written.keys().map(String::as_str).collect();
    assert_eq!(paths, expected);
    assert!(paths.contains(&LOCK_PATH));
    for e in &listing {
        let bytes = written.get(&e.path).unwrap();
        assert_eq!(e.sha256, crate::hex(&sha256(bytes)));
        assert_eq!(e.size, bytes.len());
    }

    // The lock pins exactly the listed files, and they verify.
    let lock = Lock::parse(&compiled.lock).unwrap();
    for part in &lock.parts {
        for f in &part.files {
            let entry = listing.iter().find(|e| e.path == f.path).unwrap();
            assert_eq!(entry.sha256, f.sha256);
        }
    }
    let tree: BTreeMap<String, Vec<u8>> = listing
        .iter()
        .filter(|e| e.path != LOCK_PATH)
        .map(|e| (e.path.clone(), written.get(&e.path).unwrap().clone()))
        .collect();
    let report = verify_lock(&lock, &keys, &tree);
    assert!(report.problems.is_empty(), "{:?}", report.problems);
}
