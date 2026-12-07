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

/// Every Unicode format character (general category Cf, Unicode 15.1):
/// invisible, so a value or a body could hide text in them.
const FORMAT_CHARS: &[(u32, u32)] = &[
    (0x00AD, 0x00AD),
    (0x0600, 0x0605),
    (0x061C, 0x061C),
    (0x06DD, 0x06DD),
    (0x070F, 0x070F),
    (0x0890, 0x0891),
    (0x08E2, 0x08E2),
    (0x180E, 0x180E),
    (0x200B, 0x200F),
    (0x202A, 0x202E),
    (0x2060, 0x2064),
    (0x2066, 0x206F),
    (0xFEFF, 0xFEFF),
    (0xFFF9, 0xFFFB),
    (0x110BD, 0x110BD),
    (0x110CD, 0x110CD),
    (0x13430, 0x1343F),
    (0x1BCA0, 0x1BCA3),
    (0x1D173, 0x1D17A),
    (0xE0001, 0xE0001),
    (0xE0020, 0xE007F),
];

/// The tag characters (`U+E0000`–`U+E007F`, an invisible copy of ASCII) and
/// the variation selector supplement (`U+E0100`–`U+E01EF`): never in a
/// community part's text, front matter or body (invisible prompt
/// injection, re-review of 649dcfd4).
fn invisible_payload_char(u: u32) -> bool {
    (0xE0000..=0xE007F).contains(&u) || (0xE0100..=0xE01EF).contains(&u)
}

/// Whether `c` may stand in one line of plain text (a front matter value,
/// a browser-authored description): printable characters only — no
/// control character (C0, DEL, C1 with NEL U+0085), no Unicode line or
/// paragraph separator (U+2028, U+2029), no format character (every Cf:
/// soft hyphen, zero-width and bidirectional marks, U+180E, the byte-order
/// mark, interlinear annotations, tags), no variation selector
/// (U+FE00–U+FE0F, U+E0100–U+E01EF), no private-use or non-character code
/// point (U+E000–U+F8FF, U+FDD0–U+FDEF, `…FFFE`/`…FFFF`, planes 15–16).
pub fn plain_text_char(c: char) -> bool {
    let u = u32::from(c);
    !(c.is_control()
        || matches!(u, 0x2028 | 0x2029)
        || FORMAT_CHARS.iter().any(|(lo, hi)| (*lo..=*hi).contains(&u))
        || invisible_payload_char(u)
        || (0xFE00..=0xFE0F).contains(&u)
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
    // Invisible text anywhere (re-review of 649dcfd4).
    if text.chars().any(|c| invisible_payload_char(u32::from(c))) {
        out.push(refused("community_invisible_text", path));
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
