//! The server-decided hook test job of a part (plan 16 A5b, ADR-0032
//! Amendment A5b): one fixed CI job the part's author cannot change.
//!
//! The job is not read from the parts repository. forge-marketplace writes
//! it as a pipeline of its own (source `hook_test`) whose
//! `definition_hash` is the sha256 of [`definition`] for the configured,
//! digest-pinned image; the runner builds the same bytes from this module
//! (never from `.forge-ci.yml` at the commit), checks their hash against
//! the claim, and runs the one job [`JOB_NAME`] like any other: no
//! network, read-only root, no capabilities, its limits, killed at
//! [`TIMEOUT_S`]. In addition the work tree is mounted read-only and the
//! part's directory is named by the environment variable [`PART_ENV`].
//!
//! The script runs every hook script of the part (`.js` / `.cjs` / `.mjs`
//! under `<slug>/.claude/hooks/`) with `node`, three times, each within
//! [`HOOK_LIMIT_MS`] (plan 09 §3.1: a hook is cut off after 3 s):
//!
//! | case | stdin | allowed exit |
//! |---|---|---|
//! | `event` | a `PreToolUse` event of `git status` | 0 or 2 (2 is the only intended block) |
//! | `malformed` | broken JSON | 0 (hooks fail open) |
//! | `empty` | nothing | 0 (hooks fail open) |
//!
//! Anything else — another exit code, a signal, a timeout, more than
//! 1 MiB of output — fails the job and the publish is refused
//! (`FG-AGENT-0017`). A part with no hook script passes (nothing runs).

use crate::{hex, sha256};

/// The job's name (and the only job of the definition).
pub const JOB_NAME: &str = "forge-hook-test";
/// The job's stage.
pub const STAGE: &str = "hook-test";
/// The job's timeout (`timeout: 5m`).
pub const TIMEOUT_S: u32 = 300;
/// Each hook run's limit inside the job.
pub const HOOK_LIMIT_MS: u32 = 3000;
/// The container's environment variable naming the part directory (the
/// slug; the runner checks it with [`valid_part_dir`] first).
pub const PART_ENV: &str = "FORGE_HOOK_TEST_PART";

/// The harness, one line per script line (no blank line: the CI lint
/// refuses one). Kept to printable ASCII.
const HARNESS: &[&str] = &[
    "'use strict';",
    "const fs = require('fs');",
    "const path = require('path');",
    "const { spawnSync } = require('child_process');",
    "const HOOKS = path.join('.claude', 'hooks');",
    "const EXTS = new Set(['.js', '.cjs', '.mjs']);",
    "const LIMIT_MS = 3000;",
    "function walk(dir, out) {",
    "  let entries;",
    "  try { entries = fs.readdirSync(dir, { withFileTypes: true }); }",
    "  catch (e) { if (e && e.code === 'ENOENT') return out; throw e; }",
    "  entries.sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0));",
    "  for (const e of entries) {",
    "    const p = path.join(dir, e.name);",
    "    if (e.isDirectory()) walk(p, out);",
    "    else if (e.isFile() && EXTS.has(path.extname(e.name).toLowerCase())) out.push(p);",
    "  }",
    "  return out;",
    "}",
    "const CASES = [",
    "  { name: 'event', input: JSON.stringify({ hook_event_name: 'PreToolUse', tool_name: 'Bash', tool_input: { command: 'git status' } }), allowed: [0, 2] },",
    "  { name: 'malformed', input: '{\"tool_input\":', allowed: [0] },",
    "  { name: 'empty', input: '', allowed: [0] },",
    "];",
    "const hooks = walk(HOOKS, []);",
    "if (hooks.length === 0) {",
    "  console.log('forge hook test: no hook script under .claude/hooks (nothing to run)');",
    "  process.exit(0);",
    "}",
    "let failed = 0;",
    "for (const hook of hooks) {",
    "  for (const c of CASES) {",
    "    const r = spawnSync(process.execPath, [hook], { input: c.input, timeout: LIMIT_MS, killSignal: 'SIGKILL', maxBuffer: 1 << 20,",
    "      env: { PATH: process.env.PATH || '/usr/local/bin:/usr/bin:/bin', HOME: '/tmp', CLAUDE_PROJECT_DIR: process.cwd() } });",
    "    let verdict = null;",
    "    if (r.error && r.error.code === 'ETIMEDOUT') verdict = 'timed out after ' + LIMIT_MS + ' ms';",
    "    else if (r.error) verdict = 'could not run (' + r.error.code + ')';",
    "    else if (r.signal) verdict = 'killed by ' + r.signal;",
    "    else if (!c.allowed.includes(r.status)) verdict = 'exited ' + r.status + ' (allowed: ' + c.allowed.join(', ') + ')';",
    "    if (verdict) { failed += 1; console.log('FAIL ' + hook + ' [' + c.name + ']: ' + verdict); }",
    "    else console.log('ok   ' + hook + ' [' + c.name + ']: exit ' + r.status);",
    "  }",
    "}",
    "console.log('forge hook test: ' + hooks.length + ' hook script(s), ' + failed + ' failure(s)');",
    "process.exit(failed === 0 ? 0 : 1);",
];

/// The script's lines (`sh -eu`): into the part's directory, `node` must
/// exist, the harness written to the container's `/tmp`, then run.
pub fn script() -> Vec<String> {
    let mut lines = vec![
        format!("cd \"/workspace/${{{PART_ENV}:?}}\""),
        "command -v node >/dev/null 2>&1 || { echo 'forge hook test: node is not in the image' >&2; exit 3; }".to_owned(),
        "cat > /tmp/forge-hook-test.cjs <<'FORGE_HOOK_TEST_EOF'".to_owned(),
    ];
    lines.extend(HARNESS.iter().map(|l| (*l).to_owned()));
    lines.push("FORGE_HOOK_TEST_EOF".to_owned());
    lines.push("exec node /tmp/forge-hook-test.cjs".to_owned());
    lines
}

/// `name@sha256:<64 lower-case hex>`: a digest-pinned image whose name is
/// lower-case letters, digits and `._-/:` (the runner's rule).
pub fn valid_image(image: &str) -> bool {
    let Some((name, digest)) = image.split_once("@sha256:") else {
        return false;
    };
    let name_ok = !name.is_empty()
        && name.len() <= 255
        && name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-/:".contains(&b));
    let digest_ok = digest.len() == 64
        && digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    name_ok && digest_ok
}

/// A part directory the job may be pointed at: a part slug.
pub fn valid_part_dir(slug: &str) -> bool {
    crate::manifest::valid_slug(slug)
}

/// A YAML double-quoted scalar of a printable-ASCII line.
fn quoted(line: &str) -> String {
    let mut out = String::with_capacity(line.len() + 2);
    out.push('"');
    for c in line.chars() {
        if c == '"' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// The `.forge-ci.yml` bytes of the job for `image` (`None`: the image is
/// not digest-pinned, [`valid_image`]). The same bytes on the server and on
/// the runner: their sha256 is the pipeline's `definition_hash`.
pub fn definition(image: &str) -> Option<String> {
    if !valid_image(image) {
        return None;
    }
    let mut text = format!(
        "version: 1\nstages: [{STAGE}]\njobs:\n  {JOB_NAME}:\n    stage: {STAGE}\n    image: {image}\n    timeout: {}m\n    script:\n",
        TIMEOUT_S / 60
    );
    for line in script() {
        text.push_str("      - ");
        text.push_str(&quoted(&line));
        text.push('\n');
    }
    Some(text)
}

/// The sha256 (hex) of [`definition`] for `image`.
pub fn definition_hash(image: &str) -> Option<String> {
    definition(image).map(|d| hex(&sha256(d.as_bytes())))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image() -> String {
        format!(
            "registry.internal/forge/hook-test@sha256:{}",
            "b".repeat(64)
        )
    }

    #[test]
    fn only_a_digest_pinned_image_makes_a_definition() {
        assert!(definition(&image()).is_some());
        for bad in [
            "registry.internal/node:22",
            "registry.internal/node@sha256:abc",
            &format!("Registry/node@sha256:{}", "b".repeat(64)),
            &format!("node\n  evil: 1@sha256:{}", "b".repeat(64)),
            &format!("node@sha256:{}", "B".repeat(64)),
        ] {
            assert!(definition(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn the_definition_is_fixed_by_the_image_alone() {
        let a = definition_hash(&image()).expect("hash");
        assert_eq!(definition_hash(&image()).expect("hash"), a);
        assert_eq!(a.len(), 64);
        let other = format!(
            "registry.internal/forge/hook-test@sha256:{}",
            "c".repeat(64)
        );
        assert_ne!(definition_hash(&other).expect("hash"), a);
    }

    #[test]
    fn the_script_is_printable_ascii_without_a_blank_line() {
        for line in script() {
            assert!(!line.trim().is_empty(), "blank line");
            assert!(line.len() <= 4096, "{line}");
            assert!(
                line.bytes().all(|b| (0x20..0x7f).contains(&b)),
                "not printable ASCII: {line}"
            );
        }
        assert!(script().len() <= 200);
        // The heredoc's end marker is never a line of the harness.
        assert_eq!(
            script()
                .iter()
                .filter(|l| *l == "FORGE_HOOK_TEST_EOF")
                .count(),
            1
        );
    }

    #[test]
    fn the_part_dir_is_a_slug() {
        assert!(valid_part_dir("guard-rule"));
        for bad in ["", "../x", "a/b", "A", "-a", "a b"] {
            assert!(!valid_part_dir(bad), "{bad}");
        }
    }
}
