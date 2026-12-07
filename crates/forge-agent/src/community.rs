//! The community tier's allow-list (plan 16 §10.1, ADR-0032 Amendment
//! 2026-12-04, re-review of B1): an unreviewed part is plain Markdown at
//! the paths of its kind, with a front matter in a strict one-line grammar
//! and a body that neither runs a shell line nor imports a file. No YAML
//! parser is used: anything outside the grammar is refused, so a YAML
//! feature (flow mappings, quoted or escaped keys, `?` keys, tags,
//! anchors, indentation) can never hide a key.
//!
//! | Kind | Paths | Front matter keys |
//! |---|---|---|
//! | skill | `.claude/skills/<name>/**/*.md` | `name`, `description` |
//! | agent | `.claude/agents/<name>.md` | `name`, `description`, `model` ∈ [`MODELS`] |
//! | command | `.claude/commands/**/*.md` | `description` |
//! | rule | `.claude/rules/<name>.md` | `description` |
//!
//! `<name>` is the slug's name (`@user/<name>`). Every other kind, path
//! and key is refused (`FG-AGENT-0018`).

use forge_errors::ErrorCode;

use crate::{case_key, Kind, Problem};

/// The `model` values an agent's front matter may name.
pub const MODELS: [&str; 4] = ["sonnet", "opus", "haiku", "inherit"];

/// Characters a front matter value may not start with (YAML indicators).
const VALUE_FIRST: &str = "{[&*!|>'\"?@%`#-:,";
const MAX_VALUE: usize = 1024;

/// Whether `c` may stand in one line of plain text (a front matter value,
/// a browser-authored description): printable characters only — no
/// control character (C0, DEL, C1 with NEL U+0085), no Unicode line or
/// paragraph separator (U+2028, U+2029), no invisible format character
/// that could split or hide part of a line (zero-width U+200B–U+200F,
/// bidirectional embeddings and isolates U+202A–U+202E, U+2060–U+206F,
/// the byte-order mark U+FEFF, interlinear annotations U+FFF9–U+FFFB), no
/// private-use, surrogate-free non-character or unassigned-plane code
/// point (U+E000–U+F8FF, U+FDD0–U+FDEF, `…FFFE`/`…FFFF`, planes 15–16).
pub fn plain_text_char(c: char) -> bool {
    let u = u32::from(c);
    !(c.is_control()
        || matches!(u, 0x2028 | 0x2029 | 0xFEFF)
        || (0x200B..=0x200F).contains(&u)
        || (0x202A..=0x202E).contains(&u)
        || (0x2060..=0x206F).contains(&u)
        || (0xFFF9..=0xFFFB).contains(&u)
        || (0xE000..=0xF8FF).contains(&u)
        || (0xFDD0..=0xFDEF).contains(&u)
        || (u & 0xFFFE) == 0xFFFE
        || u >= 0xF_0000)
}

fn refused(reason: &'static str, path: &str) -> Problem {
    Problem::about(ErrorCode::CommunityCapabilityNotAllowed, reason, path)
}

/// The part's name: the slug after `@user/`.
fn name_of(slug: &str) -> &str {
    slug.rsplit_once('/').map_or(slug, |(_, name)| name)
}

/// Whether a community part of `kind` named by `slug` may install `path`.
pub(crate) fn path_allowed(kind: Kind, slug: &str, path: &str) -> bool {
    let key = case_key(path);
    let name = name_of(slug);
    let md = key.ends_with(".md");
    match kind {
        Kind::Skill => md && key.starts_with(&format!(".claude/skills/{name}/")),
        Kind::Agent => key == format!(".claude/agents/{name}.md"),
        Kind::Command => md && key.starts_with(".claude/commands/"),
        Kind::Rule => key == format!(".claude/rules/{name}.md"),
        Kind::Hook | Kind::Mcp | Kind::Adapter | Kind::Base => false,
    }
}

fn keys_of(kind: Kind) -> &'static [&'static str] {
    match kind {
        Kind::Skill => &["name", "description"],
        Kind::Agent => &["name", "description", "model"],
        Kind::Command | Kind::Rule => &["description"],
        Kind::Hook | Kind::Mcp | Kind::Adapter | Kind::Base => &[],
    }
}

/// One front matter line: `key: value`, key allowed for the kind, value a
/// plain one-line scalar (module docs).
fn line_allowed(kind: Kind, line: &str, seen: &mut Vec<String>) -> bool {
    let Some((key, value)) = line.split_once(": ") else {
        return false;
    };
    if !keys_of(kind).contains(&key) || seen.iter().any(|k| k == key) {
        return false;
    }
    seen.push(key.to_owned());
    let plain = value
        .chars()
        .next()
        .is_some_and(|c| !c.is_whitespace() && !c.is_control() && !VALUE_FIRST.contains(c))
        && value.len() <= MAX_VALUE
        && value.chars().all(plain_text_char)
        && !value.contains(" #")
        && !value.contains(": ")
        && !value.ends_with(char::is_whitespace);
    plain && (key != "model" || MODELS.contains(&value))
}

/// Whether `line` imports a file: an `@` at the start or after whitespace,
/// followed by anything but whitespace (`@~/.ssh/id_rsa`, `@./x`, `@x`).
fn imports(line: &str) -> bool {
    let mut prev_space = true;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '@' && prev_space && chars.peek().is_some_and(|n| !n.is_whitespace()) {
            return true;
        }
        prev_space = c.is_whitespace();
    }
    false
}

/// Every problem of one file's content of a community part of `kind`.
pub(crate) fn content_problems(kind: Kind, path: &str, bytes: &[u8]) -> Vec<Problem> {
    let text = match std::str::from_utf8(bytes) {
        Ok(t) if !t.starts_with('\u{feff}') && !t.contains('\0') => t,
        Ok(_) | Err(_) => return vec![refused("community_file_not_text", path)],
    };
    // A CR only as part of a CRLF line ending.
    if text.replace("\r\n", "\n").contains('\r') {
        return vec![refused("community_file_not_text", path)];
    }
    let lines: Vec<&str> = text
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    let mut out = Vec::new();
    let mut body_start = 0;
    if lines
        .first()
        .is_some_and(|l| l.starts_with("---") || l.trim() == "---")
    {
        let close = lines.iter().skip(1).position(|l| *l == "---");
        let mut seen = Vec::new();
        let ok = lines.first() == Some(&"---")
            && close.is_some_and(|end| {
                lines
                    .iter()
                    .skip(1)
                    .take(end)
                    .all(|l| line_allowed(kind, l, &mut seen))
            });
        if !ok {
            out.push(refused("community_front_matter_not_allowed", path));
        }
        body_start = close.map_or(lines.len(), |end| end + 2);
    }
    // A shell line anywhere (front matter values included).
    if text.contains("!`") {
        out.push(refused("community_markdown_runs_code", path));
    }
    if lines.iter().skip(body_start).any(|l| imports(l)) {
        out.push(refused("community_import_not_allowed", path));
    }
    out
}
