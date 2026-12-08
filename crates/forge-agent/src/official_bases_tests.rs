#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // tests may fail loudly
// Tests sign with a synthetic seed (clippy.toml).
#![allow(clippy::disallowed_methods)]

//! Plan 16 §11.5 P4 (B7): the two official bases kept as sources in
//! `ops/agent-parts/bases/` parse and lint as `kind = base`, and compile
//! from a synthetic catalog of their (not yet published) inner parts — with
//! every slot at its default, with the optional slots emptied, and with a
//! replacement. Nothing here publishes: publishing an official base is a
//! human two-person act (runbook `agent-supply-chain`).

use std::collections::{BTreeMap, BTreeSet};

use crate::base_tests::{keys, reasons, signed, tree, SEED};
use crate::*;

const V2: &str = include_str!("../../../ops/agent-parts/bases/claude-code-v2-standard/part.toml");
const TMUX: &str =
    include_str!("../../../ops/agent-parts/bases/claude-code-tmux-standard/part.toml");

const HOOK_SETTINGS: &str = r#"{"hooks":{"PreToolUse":[{"hooks":[{"type":"command","command":"node .claude/hooks/kanflow-claim.js"}]}]}}"#;

/// The inner parts the bases name, by their intended slugs (synthetic
/// content: the real ones are seeded by people, runbook step 1).
fn inner_parts() -> Vec<SourcePart> {
    let o = Tier::Official;
    let md = |slug: &str, kind: &str, path: &str| {
        signed(slug, kind, "1.0.0", &[], &[(path, "synthetic\n")], o)
    };
    vec![
        signed(
            "adapter-claude-code-v2",
            "adapter",
            "1.0.0",
            &[],
            &[(
                ".claude/gitstation/adapter.json",
                "{\"schema_version\":1}\n",
            )],
            o,
        ),
        signed(
            "adapter-claude-code-tmux",
            "adapter",
            "1.0.0",
            &[],
            &[(
                ".claude/gitstation/adapter.json",
                "{\"schema_version\":1}\n",
            )],
            o,
        ),
        md("agent-planner", "agent", ".claude/agents/planner.md"),
        md(
            "agent-code-reviewer",
            "agent",
            ".claude/agents/code-reviewer.md",
        ),
        md("agent-tdd-guide", "agent", ".claude/agents/tdd-guide.md"),
        md("agent-team-lead", "agent", ".claude/agents/team-lead.md"),
        md(
            "agent-strict-reviewer",
            "agent",
            ".claude/agents/strict-reviewer.md",
        ),
        md(
            "skill-tdd-workflow",
            "skill",
            ".claude/skills/tdd-workflow/SKILL.md",
        ),
        md("rule-git-workflow", "rule", ".claude/rules/git-workflow.md"),
        md("command-kanflow", "command", ".claude/commands/kanflow.md"),
        md("command-team", "command", ".claude/commands/team.md"),
        signed(
            "hook-kanflow-claim",
            "hook",
            "1.0.0",
            &["exec"],
            &[
                (".claude/settings.json", HOOK_SETTINGS),
                (".claude/hooks/kanflow-claim.js", "process.exit(0);\n"),
            ],
            o,
        ),
        signed(
            "mcp-kanflow",
            "mcp",
            "1.0.0",
            &["network"],
            &[(
                ".mcp.json",
                r#"{"mcpServers":{"kanflow":{"type":"http","url":"https://kanflow.corp.internal/api/mcp"}}}"#,
            )],
            o,
        ),
    ]
}

fn base(toml: &str) -> BaseSource {
    let part = parse_part(&tree(toml, &[])).unwrap();
    assert_eq!(part.manifest.kind, Kind::Base);
    assert!(part.files.is_empty(), "a base installs no file");
    BaseSource {
        slug: part.manifest.slug.clone(),
        version: part.manifest.version.clone(),
        spec: part.manifest.base.clone().unwrap(),
        digest: part.digest.to_string(),
        key_id: "1".to_owned(),
        signature: sign_part(&SEED, &part.digest, Tier::Official).unwrap(),
        tier: Tier::Official,
    }
}

fn compiled(base: &BaseSource, overrides: &BTreeMap<String, Option<String>>) -> Compiled {
    let available = inner_parts();
    let keys = keys();
    compile_from_base(&BaseBuild {
        project_id: 7,
        base,
        overrides,
        additions: &[],
        available: &available,
        custom: &[],
        keys: &keys,
    })
    .unwrap_or_else(|p| panic!("{:?}", reasons(&p)))
}

fn lock_slugs(c: &Compiled) -> BTreeSet<String> {
    let lock = Lock::parse(&c.lock).unwrap();
    lock.parts.iter().map(|p| p.slug.clone()).collect()
}

#[test]
fn the_official_bases_parse_and_lint_as_bases() {
    for (toml, slug, adapter) in [
        (V2, "claude-code-v2-standard", "adapter-claude-code-v2@^1"),
        (
            TMUX,
            "claude-code-tmux-standard",
            "adapter-claude-code-tmux@^1",
        ),
    ] {
        let b = base(toml);
        assert_eq!(b.slug, slug);
        assert_eq!(b.version, "1.0.0");
        assert_eq!(b.spec.adapter, adapter);
        // Every default part has a range; every slot's default is one of them.
        assert!(
            b.spec.parts.iter().all(|p| p.contains("@^")),
            "{:?}",
            b.spec.parts
        );
        let slots: Vec<&str> = b.spec.slots.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            slots,
            ["extra-rule", "kanflow-mcp", "planner", "reviewer", "tdd"]
        );
        // Official, so no community limits; the tier check passes.
        assert!(!slug.starts_with('@'));
    }
    // The TMUX base adds the team lead and /team to the Ver2 set.
    let v2: BTreeSet<String> = base(V2).spec.parts.into_iter().collect();
    let tmux: BTreeSet<String> = base(TMUX).spec.parts.into_iter().collect();
    let extra: Vec<&String> = tmux.difference(&v2).collect();
    assert_eq!(extra, ["agent-team-lead@^1", "command-team@^1"]);
    assert!(v2.is_subset(&tmux));
}

#[test]
fn the_official_bases_compile_from_their_inner_parts() {
    let defaults = BTreeMap::new();
    let v2 = compiled(&base(V2), &defaults);
    let slugs = lock_slugs(&v2);
    assert!(slugs.contains("adapter-claude-code-v2"));
    assert!(slugs.contains("hook-kanflow-claim") && slugs.contains("mcp-kanflow"));
    assert!(!slugs.contains("agent-team-lead"));
    assert!(v2.files.contains_key(".claude/agents/planner.md"));

    let tmux = compiled(&base(TMUX), &defaults);
    let slugs = lock_slugs(&tmux);
    assert!(slugs.contains("adapter-claude-code-tmux"));
    assert!(slugs.contains("agent-team-lead") && slugs.contains("command-team"));
    // The same inputs give the same bytes.
    assert_eq!(compiled(&base(TMUX), &defaults).lock, tmux.lock);

    // Optional slots may be emptied; a slot takes a replacement of its kind.
    let swapped = BTreeMap::from([
        ("tdd".to_owned(), None),
        ("kanflow-mcp".to_owned(), None),
        (
            "reviewer".to_owned(),
            Some("agent-strict-reviewer".to_owned()),
        ),
    ]);
    let slugs = lock_slugs(&compiled(&base(V2), &swapped));
    assert!(!slugs.contains("agent-tdd-guide") && !slugs.contains("mcp-kanflow"));
    assert!(slugs.contains("agent-strict-reviewer") && !slugs.contains("agent-code-reviewer"));
}

#[test]
fn a_base_whose_inner_parts_are_not_published_does_not_resolve() {
    // Until the inner parts are seeded, the builder refuses the base
    // (FG-AGENT-0008 SelectionUnresolved), it never builds a partial model.
    let only_adapter: Vec<SourcePart> = inner_parts()
        .into_iter()
        .filter(|p| p.kind == "adapter")
        .collect();
    let keys = keys();
    let b = base(V2);
    let none = BTreeMap::new();
    let err = resolve_base(&BaseBuild {
        project_id: 7,
        base: &b,
        overrides: &none,
        additions: &[],
        available: &only_adapter,
        custom: &[],
        keys: &keys,
    })
    .unwrap_err();
    assert!(err
        .iter()
        .all(|p| p.code == forge_errors::ErrorCode::SelectionUnresolved));
}
