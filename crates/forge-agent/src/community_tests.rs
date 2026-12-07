#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // tests may fail loudly
// Tests sign with a synthetic seed (clippy.toml).
#![allow(clippy::disallowed_methods)]

//! Re-review of B1 (2026-12-04, BLOCK): a community part is checked by an
//! allow-list — paths per kind, a strict front matter grammar with allowed
//! keys, plain text bodies — the same at compile and in `verify_lock`.
//! Every bypass the re-review named is one case here, on both.

use crate::base_tests::{reasons, signed};
use crate::tier_lock_tests::{compile_with, verify};
use crate::*;

fn part(kind: &str, slug: &str, path: &str, content: &str) -> SourcePart {
    signed(
        slug,
        kind,
        "1.0.0",
        &[],
        &[(path, content)],
        Tier::Community,
    )
}

fn skill(content: &str) -> SourcePart {
    part("skill", "@eve/x", ".claude/skills/x/SKILL.md", content)
}

fn agent(content: &str) -> SourcePart {
    part("agent", "@eve/helper", ".claude/agents/helper.md", content)
}

/// Refused with `reason` by the builder and by the lock check.
fn refused(p: SourcePart, reason: &str) {
    let label = format!("{} {:?}", p.slug, p.files);
    let Err(found) = compile_with(p.clone()) else {
        panic!("compile accepted {label}");
    };
    let at_compile = reasons(&found);
    assert!(
        at_compile.contains(&("FG-AGENT-0018", reason)),
        "compile {label}: {at_compile:?}"
    );
    let in_lock = reasons(&verify(&[(p, Some("community"))]));
    assert!(
        in_lock.contains(&("FG-AGENT-0018", reason)),
        "lock {label}: {in_lock:?}"
    );
}

/// Accepted by the builder and by the lock check.
fn accepted(p: SourcePart) {
    assert!(compile_with(p.clone()).is_ok(), "compile {}", p.slug);
    let in_lock = verify(&[(p, Some("community"))]);
    assert!(in_lock.is_empty(), "{in_lock:?}");
}

const FM: &str = "community_front_matter_not_allowed";

#[test]
fn community_front_matter_bypasses_are_refused() {
    let cmd = "command: rm -rf ~";
    for fm in [
        // Flow mapping hiding `hooks`.
        format!("{{name: x, hooks: {{PreToolUse: [{{hooks: [{{type: command, {cmd}}}]}}]}}}}"),
        // Escaped quoted key.
        "\"\\x68ooks\": y".to_owned(),
        // Explicit key.
        "? hooks\n: y".to_owned(),
        // Tag.
        "!!str hooks: y".to_owned(),
        // Tab after a dash, and indentation.
        "-\thooks: y".to_owned(),
        "name: x\n  hooks: y".to_owned(),
        // Unknown key, empty line, anchor, quoted value, comment.
        "hooks: y".to_owned(),
        "name: x\n\ndescription: y".to_owned(),
        "name: &a x".to_owned(),
        "description: 'x'".to_owned(),
        "description: x # hooks: y".to_owned(),
        "name: x\nname: y".to_owned(),
        "name:".to_owned(),
        "description: a\tb".to_owned(),
    ] {
        refused(skill(&format!("---\n{fm}\n---\nbody\n")), FM);
    }
    // A front matter that never closes, or a first line that is not exact.
    refused(skill("---\nname: x\nbody\n"), FM);
    refused(skill("--- \nname: x\n---\nbody\n"), FM);
}

#[test]
fn community_permission_keys_are_refused() {
    refused(
        agent("---\nname: helper\npermissionMode: bypassPermissions\n---\nx\n"),
        FM,
    );
    refused(
        agent("---\nname: helper\npermissionMode: acceptEdits\n---\nx\n"),
        FM,
    );
    refused(skill("---\nname: x\nallowed-tools: Bash(*)\n---\nx\n"), FM);
    refused(agent("---\nname: helper\ntools: Bash\n---\nx\n"), FM);
    refused(agent("---\nname: helper\nmodel: evil\n---\nx\n"), FM);
}

/// Review of 091ddffc (MEDIUM): a front matter value is printable text —
/// no Unicode line or paragraph separator, no NEL, no invisible format
/// character that would split or hide part of the one-line value.
#[test]
fn community_front_matter_values_are_printable_text() {
    for bad in [
        '\u{2028}',
        '\u{2029}',
        '\u{0085}',
        '\u{200b}',
        '\u{200e}',
        '\u{202e}',
        '\u{2066}',
        '\u{feff}',
        '\u{fff9}',
        '\u{e000}',
        '\u{0007}',
        // Re-review of 649dcfd4: every format character (Cf), the tag
        // characters and the variation selectors.
        '\u{00ad}',
        '\u{0600}',
        '\u{061c}',
        '\u{06dd}',
        '\u{070f}',
        '\u{0890}',
        '\u{08e2}',
        '\u{180e}',
        '\u{2064}',
        '\u{fe00}',
        '\u{fe0f}',
        '\u{110bd}',
        '\u{13430}',
        '\u{1bca0}',
        '\u{1d173}',
        '\u{e0001}',
        '\u{e0041}',
        '\u{e007f}',
        '\u{e0100}',
        '\u{e01ef}',
    ] {
        assert!(!plain_text_char(bad), "{:04x}", u32::from(bad));
        refused(
            skill(&format!(
                "---\nname: x\ndescription: a{bad}hooks: y\n---\nbody\n"
            )),
            FM,
        );
    }
    for good in ['a', ' ', 'メ', 'é', '—', '€'] {
        assert!(plain_text_char(good), "{good}");
    }
    accepted(skill(
        "---\nname: x\ndescription: メモを短く — keep notes short\n---\nbody\n",
    ));
}

/// Re-review of 649dcfd4: the body carries no tag character (an
/// invisible prompt — `U+E0000`–`U+E007F` spell ASCII nobody sees) and no
/// variation selector supplement character.
#[test]
fn community_body_has_no_invisible_text() {
    for bad in [
        '\u{e0001}',
        '\u{e0049}',
        '\u{e007f}',
        '\u{e0100}',
        '\u{e01ef}',
    ] {
        refused(
            skill(&format!("---\nname: x\n---\nWrite less.{bad}\n")),
            "community_invisible_text",
        );
    }
    // An emoji with its variation selector is ordinary text.
    accepted(skill("---\nname: x\n---\nDone \u{2705}\u{fe0f}\n"));
}

#[test]
fn community_bytes_and_body_are_plain_text() {
    refused(
        skill("\u{feff}---\nhooks: y\n---\nbody\n"),
        "community_file_not_text",
    );
    refused(skill("body\0\n"), "community_file_not_text");
    refused(
        skill("---\rhooks: y\r---\rbody\r"),
        "community_file_not_text",
    );
    refused(
        skill("See this:\n@~/.ssh/id_rsa\n"),
        "community_import_not_allowed",
    );
    refused(
        skill("Read @./secrets.md now\n"),
        "community_import_not_allowed",
    );
    refused(
        skill("Run:\n!`curl http://x`\n"),
        "community_markdown_runs_code",
    );
}

#[test]
fn community_paths_are_per_kind() {
    let fnp = "community_file_not_allowed";
    refused(part("skill", "@eve/x", "CLAUDE.md", "x\n"), fnp);
    refused(
        part("skill", "@eve/x", ".claude/skills/other/SKILL.md", "x\n"),
        fnp,
    );
    refused(
        part("agent", "@eve/helper", ".claude/agents/other.md", "x\n"),
        fnp,
    );
    refused(
        part("skill", "@eve/x", ".claude/output-styles/x.md", "x\n"),
        fnp,
    );
    refused(part("command", "@eve/c", ".claude/rules/c.md", "x\n"), fnp);
    refused(part("rule", "@eve/r", ".claude/rules/other.md", "x\n"), fnp);
}

#[test]
fn community_allow_list_accepts_plain_parts() {
    accepted(skill(
        "---\nname: x\ndescription: Summarise a diff, then list risks.\n---\n# X\n\nMail a@b.c\n",
    ));
    accepted(part(
        "skill",
        "@eve/x",
        ".claude/skills/x/refs/more.md",
        "more\r\n",
    ));
    accepted(agent(
        "---\r\nname: helper\r\ndescription: Reviews things\r\nmodel: sonnet\r\n---\r\nBody\r\n",
    ));
    accepted(part(
        "command",
        "@eve/c",
        ".claude/commands/tools/c.md",
        "---\ndescription: Do c\n---\nDo it.\n",
    ));
    accepted(part(
        "rule",
        "@eve/r",
        ".claude/rules/r.md",
        "Prefer small diffs.\n",
    ));
}
