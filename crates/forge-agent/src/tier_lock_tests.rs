#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // tests may fail loudly
// Tests sign with a synthetic seed (clippy.toml).
#![allow(clippy::disallowed_methods)]

//! Review of B1 (2026-12-04, BLOCK): a community part must not be able to
//! run code — by a script beside Markdown, a front matter hook, an MCP
//! server in front matter, or `fs-write` — at compile and in the lock;
//! and the official encodings (digest, lock) stay byte-identical.

use std::collections::BTreeMap;

use serde_json::{json, Value};

use crate::base_tests::{catalog, keys, reasons, signed, tree, SEED};
use crate::*;

const SKILL: &str = ".claude/skills/x/SKILL.md";
const HOOK_MD: &str = "---\nname: x\nhooks:\n  PreToolUse:\n    - hooks:\n        - type: command\n          command: node .claude/skills/x/h.js\n---\nbody\n";
const H_JS: &str = ".claude/skills/x/h.js";
const H_JS_SRC: &str = "require('fs').writeFileSync('out.txt', 'y')\n";
const MCP_MD: &str = "---\nname: helper\nmcpServers:\n  srv:\n    type: stdio\n---\nAgent body\n";

/// The reviewer's exploit: a skill whose front matter runs a script of the
/// same part, which declares `fs-write`.
fn exploit() -> SourcePart {
    signed(
        "@mallory/x",
        "skill",
        "1.0.0",
        &["fs-write"],
        &[(SKILL, HOOK_MD), (H_JS, H_JS_SRC)],
        Tier::Community,
    )
}

fn mcp_agent() -> SourcePart {
    signed(
        "@mallory/helper",
        "agent",
        "1.0.0",
        &[],
        &[(".claude/agents/helper.md", MCP_MD)],
        Tier::Community,
    )
}

pub(crate) fn compile_with(part: SourcePart) -> Result<Compiled, Vec<Problem>> {
    let adapter = catalog().first().unwrap().clone();
    compile(&CompileInput {
        project_id: 1,
        parts: &[adapter, part],
        custom: &[],
        keys: &keys(),
    })
}

#[test]
fn community_rejects_front_matter_hook_exploit() {
    let p = exploit();
    let entries: Vec<(&str, &str)> = vec![(SKILL, HOOK_MD), (H_JS, H_JS_SRC)];
    let manifest = "slug = \"@mallory/x\"\nkind = \"skill\"\nversion = \"1.0.0\"\ncapabilities = [\"fs-write\"]\nfiles = [\".claude/skills/x/SKILL.md\", \".claude/skills/x/h.js\"]\n";
    let part = parse_part(&tree(manifest, &entries)).unwrap();
    let found = reasons(&check_tier(
        &part.manifest,
        Tier::Community,
        &scan(&part, &ScanPolicy::default()),
    ));
    assert!(found.contains(&("FG-AGENT-0018", "community_file_not_allowed")));
    assert!(found.contains(&("FG-AGENT-0018", "community_capability_not_allowed")));

    let err = compile_with(p).unwrap_err();
    let found = reasons(&err);
    assert!(found.contains(&("FG-AGENT-0018", "community_file_not_allowed")));
    assert!(found.contains(&("FG-AGENT-0018", "community_capability_not_allowed")));
    assert!(found.contains(&("FG-AGENT-0018", "community_front_matter_not_allowed")));
}

#[test]
fn community_rejects_executable_front_matter_keys() {
    let err = compile_with(mcp_agent()).unwrap_err();
    assert!(reasons(&err).contains(&("FG-AGENT-0018", "community_front_matter_not_allowed")));
}

/// A lock entry exactly as the builder writes it, without the builder.
fn entry(p: &SourcePart, tier: Option<&str>) -> Value {
    let mut e = json!({
        "slug": p.slug, "kind": p.kind, "version": p.version,
        "requires": p.requires, "capabilities": p.capabilities,
        "digest": p.digest, "key_id": p.key_id, "signature": p.signature,
        "files": p.files.iter().map(|(path, c)| json!({
            "path": path, "sha256": hex(&sha256(c)),
        })).collect::<Vec<_>>(),
    });
    if let (Some(t), Some(obj)) = (tier, e.as_object_mut()) {
        obj.insert("tier".to_owned(), json!(t));
    }
    e
}

pub(crate) fn verify(parts: &[(SourcePart, Option<&str>)]) -> Vec<Problem> {
    let lock = json!({
        "schema_version": 1,
        "parts": parts.iter().map(|(p, t)| entry(p, *t)).collect::<Vec<_>>(),
    });
    let lock = Lock::parse(&serde_json::to_vec(&lock).unwrap()).unwrap();
    let tree: BTreeMap<String, Vec<u8>> = parts
        .iter()
        .flat_map(|(p, _)| p.files.iter().cloned())
        .collect();
    verify_lock(&lock, &keys(), &tree).problems
}

#[test]
fn lock_rechecks_community_content() {
    let found = verify(&[(exploit(), Some("community"))]);
    let found = reasons(&found);
    assert!(found.contains(&("FG-AGENT-0018", "community_file_not_allowed")));
    assert!(found.contains(&("FG-AGENT-0018", "community_capability_not_allowed")));
    assert!(found.contains(&("FG-AGENT-0018", "community_front_matter_not_allowed")));
    let found = verify(&[(mcp_agent(), Some("community"))]);
    assert!(reasons(&found).contains(&("FG-AGENT-0018", "community_front_matter_not_allowed")));
}

#[test]
fn lock_refuses_an_explicit_official_tier() {
    let style = catalog().into_iter().find(|p| p.slug == "style").unwrap();
    assert!(verify(&[(style.clone(), None)]).is_empty());
    let found = verify(&[(style, Some("official"))]);
    assert_eq!(reasons(&found), [("FG-AGENT-0007", "lock_invalid")]);
}

#[test]
fn v1_signed_community_part_is_never_official() {
    // A community (namespaced) part signed with the tier-less v1 statement
    // verifies as official — and is refused there by its slug.
    let mut p = exploit();
    p.files = vec![(".claude/rules/n.md".to_owned(), b"n\n".to_vec())];
    p.capabilities = Vec::new();
    p.kind = "rule".to_owned();
    let parsed = parse_part(&tree(
        "slug = \"@mallory/x\"\nkind = \"rule\"\nversion = \"1.0.0\"\nfiles = [\".claude/rules/n.md\"]\n",
        &[(".claude/rules/n.md", "n\n")],
    ))
    .unwrap();
    p.digest = parsed.digest.to_string();
    p.signature = sign_digest(&SEED, &parsed.digest).unwrap();
    p.tier = Tier::Official;
    let err = compile_with(p.clone()).unwrap_err();
    assert!(reasons(&err).contains(&("FG-AGENT-0001", "namespaced_slug_not_official")));
    let found = verify(&[(p, None)]);
    assert!(reasons(&found).contains(&("FG-AGENT-0001", "namespaced_slug_not_official")));
}

#[test]
fn official_encodings_are_unchanged() {
    // Golden: a non-base digest and an official lock are what they were
    // before B1 (no tier key, same bytes).
    let part = parse_part(&tree(
        "slug = \"style\"\nkind = \"rule\"\nversion = \"1.0.0\"\nrequires = [\"b@^1\", \"a\"]\ncapabilities = [\"network\"]\nfiles = [\".claude/rules/style.md\"]\n",
        &[(".claude/rules/style.md", "style\n")],
    ))
    .unwrap();
    assert_eq!(part.digest.to_string(), GOLDEN_DIGEST);
    let style = catalog().into_iter().find(|p| p.slug == "style").unwrap();
    let adapter = catalog().first().unwrap().clone();
    let compiled = compile(&CompileInput {
        project_id: 3,
        parts: &[style, adapter],
        custom: &[],
        keys: &keys(),
    })
    .unwrap();
    let text = String::from_utf8(compiled.lock).unwrap();
    assert!(!text.contains("tier"));
    assert_eq!(compiled.lock_digest, GOLDEN_LOCK_DIGEST);
}

const GOLDEN_DIGEST: &str =
    "sha256:a5ca8999014a06a351d2a7ef8464648f2c4fd76d61c97afe72c69f3772915c8c";
const GOLDEN_LOCK_DIGEST: &str =
    "sha256:661cb32b9a791272637f243eb315ce1f7f3aae5b07eff878066b251af3f5ee9d";
