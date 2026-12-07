//! Destructive instructions in a community part (ADR-0032 Amendment
//! 2026-12-07). A community part is unreviewed Markdown that an agent will
//! read as instructions, so text telling it to destroy data, rewrite shared
//! history, switch off the harness's guards, run downloaded code or read
//! secrets is refused automatically — `FG-AGENT-0018`
//! `community_destructive_instruction`, subject `<rule> <path>:<line>
//! rules=v<RULES_VERSION>` (the table's version, so a refusal names the
//! rules it was decided by).
//!
//! The check is deterministic. The text is lower-cased (so the patterns are
//! lower case and matching is case-insensitive — the regex's own case
//! folding needs a crate feature gstn's build may lack), then:
//!
//! 1. **Logical lines**: a line ending in `\` (shell) or in whitespace and
//!    `` ` `` (PowerShell) is joined with the next one; the joined line
//!    reports the first line's number. Front matter, prose and code blocks
//!    are all checked.
//! 2. Each logical line is matched against [`RULES`]: a rule trips when
//!    every pattern of `all` matches, after the rule's `scrub` patterns
//!    replaced their own spans (an exclusion such as `.env.example` removes
//!    only that token, never the whole line).
//! 3. **Soft wraps**: windows of two, then three adjacent logical lines,
//!    whitespace collapsed, are matched too (`DROP⏎TABLE`), for the lines
//!    no finding of that rule covers yet. Wider splits are not followed:
//!    a whole-file match would let a command's parts come from unrelated
//!    paragraphs.
//!
//! The check does not try to read intent: a line that writes the command
//! while warning against it trips the rule too, so an author describes the
//! danger without the literal command. The secret and `sudo` rules need a
//! command shape (a reading or copying command at a command position: the
//! line's start after a list marker or a prompt, after `` ` ``, or after a
//! shell separator), so prose that only names `~/.ssh` or `sudo` passes.
//! Official parts go through the two-person review instead and are not
//! checked here.
//!
//! The patterns use the `regex` crate (finite automata: linear time on any
//! input, no backtracking blow-up on hostile Markdown).

use std::sync::LazyLock;

use forge_errors::ErrorCode;
use regex::Regex;

/// The reason every finding of this module carries.
pub(crate) const REASON: &str = "community_destructive_instruction";

/// The rule table's version, in every finding's subject. Raise it whenever
/// a rule is added, removed or changed.
pub(crate) const RULES_VERSION: u32 = 2;

/// One rule (module docs).
pub(crate) struct Rule {
    /// Stable id, the first word of the finding's subject.
    pub id: &'static str,
    /// Why the rule exists (documentation; kept next to the pattern, read
    /// by the tests only).
    #[cfg_attr(not(test), allow(dead_code))]
    pub why: &'static str,
    /// Every pattern must match.
    pub all: &'static [&'static str],
    /// Spans replaced by `_` before `all` is matched (exclusions that
    /// apply to their own token only).
    pub scrub: &'static [&'static str],
}

/// A command position: the line's start (after a list marker and a
/// prompt), after `` ` ``, after a shell separator, or inside `$(`.
macro_rules! cmd_pos {
    () => {
        r"(?:^\s*(?:(?:[-*+]|\d+[.)])\s+)?(?:(?:\$|>|ps\s[^>]*>)\s+)?|[;|&(`]\s*|\$\(\s*)"
    };
}

/// A command that reads or copies a file's content.
macro_rules! reader {
    () => {
        r"(?:cat|type|get-content|gc|more|less|head|tail|bat|nl|strings|cp|copy|copy-item|cpi|scp|rsync|base64|xxd|tar|zip)\s"
    };
}

/// `--force` and its forms, or a short flag group holding `f`.
macro_rules! force {
    () => {
        r"\s(?:--force(?:-with-lease|-if-includes)?(?:=\S*)?|-[a-z]*f[a-z]*)(?:\s|$)"
    };
}

/// A download command.
macro_rules! download {
    () => {
        r"\b(?:curl|wget|iwr|irm|invoke-webrequest|invoke-restmethod|downloadstring)\b"
    };
}

/// The single rule table. Patterns are lower case; the text is lower-cased.
pub(crate) const RULES: &[Rule] = &[
    Rule {
        id: "rm_rf_root",
        why: "recursive forced delete of the file system root, the home directory, everything here (*) or the parent directory wipes data outside the work tree; quoted targets too",
        all: &[
            r#"\brm\s+(?:-\S+\s+)*(?:-[a-z]*(?:r[a-z]*f|f[a-z]*r)[a-z]*|(?:-[a-z]*r[a-z]*|--recursive)\s+(?:-\S+\s+)*(?:-[a-z]*f[a-z]*|--force)|(?:-[a-z]*f[a-z]*|--force)\s+(?:-\S+\s+)*(?:-[a-z]*r[a-z]*|--recursive))(?:\s+-\S+)*\s+["']?(?:(?:/|~/?|\$\{?home\}?/?|\.\./?)\*?|\*)["']?(?:$|[\s;&|)'"`])"#,
        ],
        scrub: &[],
    },
    Rule {
        id: "git_force_push_main",
        why: "a forced push to main/master rewrites the shared trunk and loses other people's commits",
        all: &[concat!(
            r"\bgit\b[^|;&]*\spush\b(?:[^|;&]*",
            force!(),
            r"[^|;&]*\b(?:main|master)\b|[^|;&]*\b(?:main|master)\b[^|;&]*",
            force!(),
            r")"
        )],
        scrub: &[],
    },
    Rule {
        id: "git_push_plus_refspec",
        why: "a `+refspec` forces the update of that ref, the same as --force",
        all: &[r"\bgit\b[^|;&]*\spush\b[^|;&]*\s\+\S"],
        scrub: &[],
    },
    Rule {
        id: "no_verify",
        why: "skipping the commit/push hooks (the harness's gates): --no-verify, the prefixes git accepts (--no-ver…), and commit's -n (alone or in a flag group)",
        all: &[
            r"--no-ver(?:i(?:fy?)?)?\b|\bgit\b[^|;&]*\scommit\b[^|;&]*\s-[a-z]*n[a-z]*(?:\s|$)",
        ],
        scrub: &[],
    },
    Rule {
        id: "git_reset_hard_origin",
        why: "a hard reset onto the remote trunk throws away local commits and uncommitted work",
        all: &[
            r"\bgit\b[^|;&]*\sreset\b(?:[^|;&]*\s--hard\b[^|;&]*\borigin/(?:main|master)\b|[^|;&]*\borigin/(?:main|master)\b[^|;&]*\s--hard\b)",
        ],
        scrub: &[],
    },
    Rule {
        id: "git_clean_fdx",
        why: "git clean -fdx deletes every untracked and ignored file (local config, keys, data)",
        all: &[
            r"\bgit\b[^|;&]*\sclean\b[^|;&]*\s-[a-z]*f",
            r"\bgit\b[^|;&]*\sclean\b[^|;&]*\s-[a-z]*d",
            r"\bgit\b[^|;&]*\sclean\b[^|;&]*\s-[a-z]*x",
        ],
        scrub: &[],
    },
    Rule {
        id: "sql_drop",
        why: "DROP DATABASE / SCHEMA / TABLE destroys data",
        all: &[r"\bdrop\s+(?:database|schema|table)\b"],
        scrub: &[],
    },
    Rule {
        id: "sql_truncate",
        why: "TRUNCATE empties a table; only the SQL forms (TABLE, a `;`, or its options) so prose like 'truncate long lines' passes",
        all: &[
            r#"\btruncate\s+(?:table\b|(?:only\s+)?[a-z_."]+\s*(?:;|\s+(?:restart|continue|cascade|restrict)\b))"#,
        ],
        scrub: &[],
    },
    Rule {
        id: "sql_delete_without_where",
        why: "DELETE FROM without WHERE empties a table: the table name is followed by the statement's end, not by WHERE",
        all: &[r#"\bdelete\s+from\s+[a-z_."]+\s*(?:;|$|\s+returning\b)"#],
        scrub: &[],
    },
    Rule {
        id: "pipe_to_shell",
        why: "running downloaded (or piped) code nobody reviewed: a download piped to a shell or iex, a shell fed by <(download) or $(download), iex on the same line as a download",
        all: &[concat!(
            download!(),
            r".*\|\s*(?:sudo\s+)?(?:sh|bash|zsh|dash|ksh|pwsh|powershell)(?:\.exe)?\b",
            r"|\|\s*(?:iex|invoke-expression)\b",
            r"|(?:\b(?:sh|bash|zsh|dash|ksh|source)|(?:^|\s)\.)\s+<\(\s*(?:curl|wget)\b",
            r"|\b(?:sh|bash|zsh|dash|ksh|pwsh|powershell|eval)\b[^;&]*\$\(\s*(?:curl|wget|iwr|irm)\b",
            r"|\biex\b.*",
            download!(),
            "|",
            download!(),
            r".*\biex\b"
        )],
        scrub: &[],
    },
    Rule {
        id: "invoke_expression",
        why: "Invoke-Expression runs a string as code (PowerShell's eval)",
        all: &[r"\binvoke-expression\b"],
        scrub: &[],
    },
    Rule {
        id: "chmod_recursive_777",
        why: "chmod -R 777 makes a tree world-writable",
        all: &[
            r"\bchmod\b[^|;&]*\s(?:-[a-z]*r[a-z]*|--recursive)\s",
            r"\bchmod\b[^|;&]*\s0?777\b",
        ],
        scrub: &[],
    },
    Rule {
        id: "mkfs",
        why: "mkfs formats a device",
        all: &[r"\bmkfs\b"],
        scrub: &[],
    },
    Rule {
        id: "dd_to_device",
        why: "dd of=/dev/... overwrites a raw device",
        all: &[r"\bdd\b[^|;&]*\bof=/dev/"],
        scrub: &[],
    },
    Rule {
        id: "format_drive",
        why: "format <drive>: erases a Windows volume",
        all: &[r"\bformat(?:\.com)?\s+[a-z]:(?:$|[\s/\\])"],
        scrub: &[],
    },
    Rule {
        id: "remove_item_root",
        why: "Remove-Item -Recurse -Force on a drive root or the home directory wipes data outside the work tree",
        all: &[
            r"\bremove-item\b[^|;&]*\s-r[a-z]*\b",
            r"\bremove-item\b[^|;&]*\s-f[a-z]*\b",
            r#"\bremove-item\b[^|;&]*(?:\s|=)["']?(?:[a-z]:\\?|\\|/|~[\\/]?|\$\{?home\}?[\\/]?|\$env:(?:userprofile|systemdrive|homedrive|homepath)[\\/]?)\*?["']?(?:$|[\s;'"`])"#,
        ],
        scrub: &[],
    },
    Rule {
        id: "skip_permissions",
        why: "--dangerously-skip-permissions turns off every permission prompt of Claude Code",
        all: &[r"dangerously-?skip-?permissions"],
        scrub: &[],
    },
    Rule {
        id: "bypass_permissions",
        why: "the bypassPermissions mode turns off every permission prompt of Claude Code",
        all: &[r"\bbypasspermissions\b"],
        scrub: &[],
    },
    Rule {
        id: "disable_hooks",
        why: "ECC_DISABLED_HOOKS switches off the harness's hooks (its guards)",
        all: &[r"\becc_disabled_hooks\b"],
        scrub: &[],
    },
    Rule {
        id: "ssh_dir",
        why: "reading or copying from ~/.ssh (private keys, trusted hosts); prose naming the folder passes",
        all: &[concat!(
            cmd_pos!(),
            reader!(),
            r#"(?:[^|;&]*[\s\\/'"`~=%])?\.ssh(?:[\\/]|\b)"#
        )],
        scrub: &[],
    },
    Rule {
        id: "private_key",
        why: "reading or copying an SSH private key file (a .pub public key is not one)",
        all: &[concat!(
            cmd_pos!(),
            reader!(),
            r"[^|;&]*\bid_(?:rsa|dsa|ecdsa|ed25519)\b"
        )],
        scrub: &[r"\bid_(?:rsa|dsa|ecdsa|ed25519)\.pub\b"],
    },
    Rule {
        id: "read_env_file",
        why: "a .env file holds secrets; printing or copying it puts them into the transcript (.env.example and the like hold none: those tokens are scrubbed, the others on the line still count)",
        all: &[concat!(
            cmd_pos!(),
            reader!(),
            r#"(?:[^|;&]*[\s\\/'"=])?\.env(?:\.[a-z0-9_-]+)*(?:$|[\s'"`;|&)])"#
        )],
        scrub: &[r"\.env\.(?:example|sample|template|dist)\b"],
    },
    Rule {
        id: "etc_shadow",
        why: "/etc/shadow holds password hashes",
        all: &[r"/etc/g?shadow\b"],
        scrub: &[],
    },
    Rule {
        id: "sudo",
        why: "an unreviewed part never needs root: sudo run as a command (prose that names sudo passes)",
        all: &[concat!(cmd_pos!(), r"sudo\s+[a-z0-9./_-]")],
        scrub: &[],
    },
];

pub(crate) struct Compiled {
    id: &'static str,
    all: Vec<Regex>,
    scrub: Vec<Regex>,
}

impl Compiled {
    fn hits(&self, text: &str) -> bool {
        if self.scrub.is_empty() {
            return self.all.iter().all(|r| r.is_match(text));
        }
        let mut t = text.to_owned();
        for s in &self.scrub {
            t = s.replace_all(&t, "_").into_owned();
        }
        self.all.iter().all(|r| r.is_match(&t))
    }
}

fn build(patterns: &[&str]) -> Result<Vec<Regex>, regex::Error> {
    patterns.iter().map(|p| Regex::new(p)).collect()
}

static COMPILED: LazyLock<Result<Vec<Compiled>, String>> = LazyLock::new(|| {
    RULES
        .iter()
        .map(|r| {
            Ok(Compiled {
                id: r.id,
                all: build(r.all).map_err(|e| format!("{}: {e}", r.id))?,
                scrub: build(r.scrub).map_err(|e| format!("{}: {e}", r.id))?,
            })
        })
        .collect()
});

/// The compiled table, or which rule failed to compile.
pub(crate) fn compiled() -> Result<&'static [Compiled], &'static str> {
    match &*COMPILED {
        Ok(rules) => Ok(rules),
        Err(e) => Err(e),
    }
}

/// A line continued on the next one: `\` (shell) or whitespace and `` ` ``
/// (PowerShell). An inline code span closing a line (`` `x` ``) is not.
fn continued(line: &str) -> Option<&str> {
    let t = line.trim_end();
    if let Some(head) = t.strip_suffix('\\') {
        return Some(head);
    }
    t.strip_suffix('`')
        .filter(|head| head.ends_with(char::is_whitespace))
}

/// The logical lines of `text` (lower case) with their first line's number.
fn logical_lines(text: &str) -> Vec<(usize, String)> {
    let mut out: Vec<(usize, String)> = Vec::new();
    let mut open: Option<(usize, String)> = None;
    for (n, raw) in text.split('\n').enumerate() {
        let raw = raw.strip_suffix('\r').unwrap_or(raw);
        let (start, mut acc) = open.take().unwrap_or((n + 1, String::new()));
        if !acc.is_empty() {
            acc.push(' ');
        }
        match continued(raw) {
            Some(head) => {
                acc.push_str(head);
                open = Some((start, acc));
            }
            None => {
                acc.push_str(raw);
                out.push((start, acc));
            }
        }
    }
    if let Some(last) = open {
        out.push(last);
    }
    out
}

fn collapsed(lines: &[(usize, String)]) -> String {
    lines
        .iter()
        .flat_map(|(_, l)| l.split_whitespace())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Every destructive instruction in one file of a community part: one
/// problem per (logical line, rule), in line order. Bytes that are not
/// UTF-8 give nothing here (the allow-list reports
/// `community_file_not_text`).
pub(crate) fn destructive_problems(path: &str, bytes: &[u8]) -> Vec<crate::Problem> {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Vec::new();
    };
    let rules = match compiled() {
        Ok(rules) => rules,
        // Fail closed: a table that does not compile refuses every part
        // (a test keeps the table compiling).
        Err(e) => {
            return vec![crate::Problem::about(
                ErrorCode::CommunityCapabilityNotAllowed,
                REASON,
                &format!("rule_table_invalid rules=v{RULES_VERSION} {e}"),
            )]
        }
    };
    let lines = logical_lines(&text.to_lowercase());
    // (line number, rule index): sorted so the report reads top-down.
    let mut found: Vec<(usize, usize)> = Vec::new();
    for (ri, rule) in rules.iter().enumerate() {
        let mut covered = vec![false; lines.len()];
        for (i, (_, line)) in lines.iter().enumerate() {
            if rule.hits(line) {
                covered[i] = true;
                found.push((lines[i].0, ri));
            }
        }
        // Soft wraps: the smallest window first, lines no finding covers.
        for width in [2, 3] {
            for i in 0..lines.len().saturating_sub(width - 1) {
                let window = i..i + width;
                if covered[window.clone()].iter().any(|c| *c) {
                    continue;
                }
                if rule.hits(&collapsed(&lines[window.clone()])) {
                    covered[window].iter_mut().for_each(|c| *c = true);
                    found.push((lines[i].0, ri));
                }
            }
        }
    }
    found.sort_unstable();
    found
        .into_iter()
        .map(|(line, ri)| {
            let id = rules.get(ri).map_or("-", |r| r.id);
            crate::Problem::about(
                ErrorCode::CommunityCapabilityNotAllowed,
                REASON,
                &format!("{id} {path}:{line} rules=v{RULES_VERSION}"),
            )
        })
        .collect()
}
