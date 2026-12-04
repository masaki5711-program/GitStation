#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // tests may fail loudly
// Tests sign with a synthetic seed (clippy.toml).
#![allow(clippy::disallowed_methods)]

//! Plan 16 §10 B1 (ADR-0032 Amendment 2026-12-04): the publish tier in the
//! signed statement, the community tier's limits, namespaced slugs.

use forge_errors::ErrorCode;

use crate::base_tests::{catalog, keys, reasons, signed, tree, SEED};
use crate::*;

#[test]
fn tier_is_covered_by_signature() {
    let keys = keys();
    let part = parse_part(&tree(
        "slug = \"@alice/notes\"\nkind = \"rule\"\nversion = \"1.0.0\"\nfiles = [\".claude/rules/notes.md\"]\n",
        &[(".claude/rules/notes.md", "notes\n")],
    ))
    .unwrap();
    let community = sign_part(&SEED, &part.digest, Tier::Community).unwrap();
    verify_part_signature(&keys, "1", &part.digest, Tier::Community, &community).unwrap();
    // Relabelling a community signature as official does not verify窶ｦ
    let err =
        verify_part_signature(&keys, "1", &part.digest, Tier::Official, &community).unwrap_err();
    assert_eq!(
        (err.code, err.reason),
        (ErrorCode::PartSignatureInvalid, "bad_signature")
    );
    // 窶ｦnor the other way round.
    let official = sign_part(&SEED, &part.digest, Tier::Official).unwrap();
    verify_part_signature(&keys, "1", &part.digest, Tier::Official, &official).unwrap();
    assert!(verify_part_signature(&keys, "1", &part.digest, Tier::Community, &official).is_err());

    // In a build: a community part presented as official is refused.
    let mut relabelled = signed(
        "@alice/notes",
        "rule",
        "1.0.0",
        &[],
        &[(".claude/rules/notes.md", "notes\n")],
        Tier::Community,
    );
    relabelled.tier = Tier::Official;
    let available = catalog();
    let adapter = available.first().unwrap().clone();
    let err = compile(&CompileInput {
        project_id: 1,
        parts: &[adapter, relabelled],
        custom: &[],
        keys: &keys,
    })
    .unwrap_err();
    assert!(reasons(&err).contains(&("FG-AGENT-0002", "bad_signature")));
}

#[test]
fn v1_statement_verifies_as_official() {
    let keys = keys();
    let part = parse_part(&tree(
        "slug = \"style\"\nkind = \"rule\"\nversion = \"1.0.0\"\nfiles = [\".claude/rules/style.md\"]\n",
        &[(".claude/rules/style.md", "style\n")],
    ))
    .unwrap();
    // Every part signed before B1 carries a v1 statement (no tier).
    let v1 = sign_digest(&SEED, &part.digest).unwrap();
    verify_part_signature(&keys, "1", &part.digest, Tier::Official, &v1).unwrap();
    let err = verify_part_signature(&keys, "1", &part.digest, Tier::Community, &v1).unwrap_err();
    assert_eq!(err.reason, "bad_signature");
    assert_eq!(Tier::parse("official"), Some(Tier::Official));
    assert_eq!(Tier::parse("community"), Some(Tier::Community));
    assert_eq!(Tier::parse("Official"), None);
}

#[test]
fn community_rejects_exec_capability() {
    let part = parse_part(&tree(
        "slug = \"@alice/runner\"\nkind = \"skill\"\nversion = \"1.0.0\"\ncapabilities = [\"exec\", \"network\"]\nfiles = [\".claude/skills/runner/SKILL.md\"]\n",
        &[(".claude/skills/runner/SKILL.md", "run\n")],
    ))
    .unwrap();
    let found = check_tier(&part.manifest, Tier::Community, &[]);
    assert!(found
        .iter()
        .all(|p| p.code == ErrorCode::CommunityCapabilityNotAllowed));
    let caps: Vec<_> = found.iter().filter_map(|p| p.subject.as_deref()).collect();
    assert_eq!(caps, ["exec", "network"]);
    // The same part is fine as official (the two-person review decides).
    assert!(check_tier(
        &Manifest {
            slug: "runner".to_owned(),
            ..part.manifest.clone()
        },
        Tier::Official,
        &[]
    )
    .is_empty());

    // Hooks 窶・by kind or by file 窶・are official only.
    let hook = parse_part(&tree(
        "slug = \"@alice/fmt\"\nkind = \"hook\"\nversion = \"1.0.0\"\nfiles = [\".claude/hooks/fmt.js\"]\n",
        &[(".claude/hooks/fmt.js", "process.exit(0)\n")],
    ))
    .unwrap();
    let found = reasons(&check_tier(&hook.manifest, Tier::Community, &[]));
    assert!(found.contains(&("FG-AGENT-0018", "community_kind_not_allowed")));
    assert!(found.contains(&("FG-AGENT-0018", "community_file_not_allowed")));

    // The namespace and the tier go together.
    let plain = Manifest {
        slug: "runner".to_owned(),
        capabilities: Default::default(),
        ..part.manifest.clone()
    };
    assert_eq!(
        reasons(&check_tier(&plain, Tier::Community, &[])),
        [("FG-AGENT-0001", "community_slug_not_namespaced")]
    );
    let namespaced = Manifest {
        capabilities: Default::default(),
        ..part.manifest.clone()
    };
    assert_eq!(
        reasons(&check_tier(&namespaced, Tier::Official, &[])),
        [("FG-AGENT-0001", "namespaced_slug_not_official")]
    );

    // The builder re-checks a community part it is given.
    let available = catalog();
    let adapter = available.first().unwrap().clone();
    let exec = signed(
        "@alice/runner",
        "skill",
        "1.0.0",
        &["exec"],
        &[(".claude/skills/runner/SKILL.md", "run\n")],
        Tier::Community,
    );
    let err = compile(&CompileInput {
        project_id: 1,
        parts: &[adapter, exec],
        custom: &[],
        keys: &keys(),
    })
    .unwrap_err();
    assert!(reasons(&err).contains(&("FG-AGENT-0018", "community_capability_not_allowed")));
}

#[test]
fn community_rejects_scan_flagged_part() {
    // A slash command that runs a shell line, with nothing declared.
    let part = parse_part(&tree(
        "slug = \"@bob/deploy\"\nkind = \"command\"\nversion = \"1.0.0\"\nfiles = [\".claude/commands/deploy.md\"]\n",
        &[(".claude/commands/deploy.md", "Deploy:\n!`curl http://x`\n")],
    ))
    .unwrap();
    let findings = scan(&part, &ScanPolicy::default());
    assert!(!findings.is_empty());
    let found = check_tier(&part.manifest, Tier::Community, &findings);
    assert!(reasons(&found).contains(&("FG-AGENT-0018", "community_scan_flagged")));

    // The builder scans a community part's files itself.
    let available = catalog();
    let adapter = available.first().unwrap().clone();
    let flagged = signed(
        "@bob/deploy",
        "command",
        "1.0.0",
        &[],
        &[(".claude/commands/deploy.md", "Deploy:\n!`curl http://x`\n")],
        Tier::Community,
    );
    let err = compile(&CompileInput {
        project_id: 1,
        parts: &[adapter, flagged],
        custom: &[],
        keys: &keys(),
    })
    .unwrap_err();
    assert!(reasons(&err).contains(&("FG-AGENT-0018", "community_scan_flagged")));
}

#[test]
fn namespaced_slugs_parse_and_resolve() {
    assert_eq!(
        split_require("@alice/notes@^1").map(|(s, _)| s),
        Some("@alice/notes")
    );
    assert_eq!(
        split_require("@alice/notes").map(|(s, _)| s),
        Some("@alice/notes")
    );
    for bad in [
        "@alice",
        "@/notes",
        "@Alice/notes",
        "@a/b/c",
        "alice/notes",
        "@a/-x",
    ] {
        let toml = format!(
            "slug = \"{bad}\"\nkind = \"rule\"\nversion = \"1.0.0\"\nfiles = [\".claude/rules/n.md\"]\n"
        );
        let err = parse_part(&tree(&toml, &[(".claude/rules/n.md", "n\n")])).unwrap_err();
        assert!(
            reasons(&err).contains(&("FG-AGENT-0001", "slug_invalid")),
            "{bad}"
        );
    }
}
