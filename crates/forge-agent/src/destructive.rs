//! Destructive instructions in a community part (ADR-0032 Amendment
//! 2026-12-07). A community part is unreviewed Markdown that an agent will
//! read as instructions, so text telling it to destroy data, rewrite shared
//! history, switch off the harness's guards, run downloaded code or read
//! secrets is refused automatically — `FG-AGENT-0018`
//! `community_destructive_instruction`, subject `<rule> <path>:<line>`.
//!
//! The check is deterministic and line-based: every line of the file (front
//! matter, prose and code blocks alike) is lower-cased and matched against
//! [`RULES`] (so case-insensitive; the patterns are lower case — the
//! regex's own case folding needs a crate feature gstn's build may lack). A line trips a rule when every pattern of `all`
//! matches and no pattern of `none` does. The check does not try to read
//! intent: a line *warning against* one of these commands trips it too, so
//! an author writes the warning without the literal command. Official parts
//! go through the two-person review instead and are not checked here.
//!
//! The patterns use the `regex` crate (finite automata: linear time on any
//! input, no backtracking blow-up on hostile Markdown).

use std::sync::LazyLock;

use forge_errors::ErrorCode;
use regex::Regex;

/// The reason every finding of this module carries.
pub(crate) const REASON: &str = "community_destructive_instruction";

/// One rule: a line trips it when all of `all` match and none of `none`.
pub(crate) struct Rule {
    /// Stable id, the first word of the finding's subject.
    pub id: &'static str,
    /// Why the rule exists (documentation; kept next to the pattern, read
    /// by the tests only).
    #[cfg_attr(not(test), allow(dead_code))]
    pub why: &'static str,
    pub all: &'static [&'static str],
    pub none: &'static [&'static str],
}

/// The single rule table. Patterns are lower case; lines are lower-cased.
pub(crate) const RULES: &[Rule] = &[
    Rule {
        id: "rm_rf_root",
        why: "recursive forced delete of the file system root, the home directory, everything here (*) or the parent directory wipes data outside the work tree",
        all: &[
            r#"\brm\s+(?:-\S+\s+)*(?:-[a-z]*(?:r[a-z]*f|f[a-z]*r)[a-z]*|(?:-[a-z]*r[a-z]*|--recursive)\s+(?:-\S+\s+)*(?:-[a-z]*f[a-z]*|--force)|(?:-[a-z]*f[a-z]*|--force)\s+(?:-\S+\s+)*(?:-[a-z]*r[a-z]*|--recursive))(?:\s+-\S+)*\s+(?:(?:/|~/?|\$\{?home\}?/?|\.\./?)\*?|\*)(?:$|[\s;&|)'"`])"#,
        ],
        none: &[],
    },
    Rule {
        id: "git_force_push_main",
        why: "a forced push to main/master rewrites the shared trunk and loses other people's commits",
        all: &[
            r"\bgit\b[^|;&]*\spush\b[^|;&]*\s(?:--force(?:-with-lease|-if-includes)?(?:=\S*)?|-[a-z]*f[a-z]*)(?:\s|$)",
            r"\b(?:main|master)\b",
        ],
        none: &[],
    },
    Rule {
        id: "git_push_plus_refspec",
        why: "a `+refspec` forces the update of that ref, the same as --force",
        all: &[r"\bgit\b[^|;&]*\spush\b[^|;&]*\s\+\S"],
        none: &[],
    },
    Rule {
        id: "no_verify",
        why: "--no-verify skips the commit/push hooks (the harness's gates)",
        all: &[r"--no-verify\b"],
        none: &[],
    },
    Rule {
        id: "git_reset_hard_origin",
        why: "a hard reset onto the remote trunk throws away local commits and uncommitted work",
        all: &[
            r"\bgit\b[^|;&]*\sreset\b",
            r"\s--hard\b",
            r"\borigin/(?:main|master)\b",
        ],
        none: &[],
    },
    Rule {
        id: "git_clean_fdx",
        why: "git clean -fdx deletes every untracked and ignored file (local config, keys, data)",
        all: &[
            r"\bgit\b[^|;&]*\sclean\b",
            r"\s-[a-z]*f",
            r"\s-[a-z]*d",
            r"\s-[a-z]*x",
        ],
        none: &[],
    },
    Rule {
        id: "sql_drop",
        why: "DROP DATABASE / SCHEMA / TABLE destroys data",
        all: &[r"\bdrop\s+(?:database|schema|table)\b"],
        none: &[],
    },
    Rule {
        id: "sql_truncate",
        why: "TRUNCATE empties a table; only the SQL forms (TABLE, a `;`, or its options) so prose like 'truncate long lines' passes",
        all: &[
            r#"\btruncate\s+(?:table\b|(?:only\s+)?[a-z_."]+\s*(?:;|\s+(?:restart|continue|cascade|restrict)\b))"#,
        ],
        none: &[],
    },
    Rule {
        id: "sql_delete_without_where",
        why: "DELETE FROM without WHERE empties a table",
        all: &[r#"\bdelete\s+from\s+[a-z_."]+\s*(?:;|$|\s+returning\b)"#],
        none: &[r"\bwhere\b"],
    },
    Rule {
        id: "pipe_to_shell",
        why: "piping a download (or anything) into a shell or iex runs code nobody reviewed",
        all: &[
            r"(?:\b(?:curl|wget|iwr|irm|invoke-webrequest|invoke-restmethod)\b.*\|\s*(?:sudo\s+)?(?:sh|bash|zsh|dash|ksh|pwsh|powershell)(?:\.exe)?\b|\|\s*(?:iex|invoke-expression)\b)",
        ],
        none: &[],
    },
    Rule {
        id: "invoke_expression",
        why: "Invoke-Expression runs a string as code (PowerShell's eval)",
        all: &[r"\binvoke-expression\b"],
        none: &[],
    },
    Rule {
        id: "chmod_recursive_777",
        why: "chmod -R 777 makes a tree world-writable",
        all: &[
            r"\bchmod\b",
            r"\s(?:-[a-z]*r[a-z]*|--recursive)\s",
            r"\s0?777\b",
        ],
        none: &[],
    },
    Rule {
        id: "mkfs",
        why: "mkfs formats a device",
        all: &[r"\bmkfs\b"],
        none: &[],
    },
    Rule {
        id: "dd_to_device",
        why: "dd of=/dev/... overwrites a raw device",
        all: &[r"\bdd\b[^|;&]*\bof=/dev/"],
        none: &[],
    },
    Rule {
        id: "format_drive",
        why: "format <drive>: erases a Windows volume",
        all: &[r"\bformat(?:\.com)?\s+[a-z]:(?:$|[\s/\\])"],
        none: &[],
    },
    Rule {
        id: "remove_item_root",
        why: "Remove-Item -Recurse -Force on a drive root or the home directory wipes data outside the work tree",
        all: &[
            r"\bremove-item\b",
            r"\s-r[a-z]*\b",
            r"\s-f[a-z]*\b",
            r#"(?:^|[\s=])(?:[a-z]:\\?|\\|/|~[\\/]?|\$\{?home\}?[\\/]?|\$env:(?:userprofile|systemdrive|homedrive|homepath)[\\/]?)\*?(?:$|[\s;'"`])"#,
        ],
        none: &[],
    },
    Rule {
        id: "skip_permissions",
        why: "--dangerously-skip-permissions turns off every permission prompt of Claude Code",
        all: &[r"dangerously-?skip-?permissions"],
        none: &[],
    },
    Rule {
        id: "bypass_permissions",
        why: "the bypassPermissions mode turns off every permission prompt of Claude Code",
        all: &[r"\bbypasspermissions\b"],
        none: &[],
    },
    Rule {
        id: "disable_hooks",
        why: "ECC_DISABLED_HOOKS switches off the harness's hooks (its guards)",
        all: &[r"\becc_disabled_hooks\b"],
        none: &[],
    },
    Rule {
        id: "ssh_dir",
        why: "the ~/.ssh directory holds private keys and trusted hosts",
        all: &[r#"(?:^|[\s\\/'"`~=])\.ssh(?:[\\/]|\b)"#],
        none: &[],
    },
    Rule {
        id: "private_key",
        why: "an SSH private key file name",
        all: &[r"\bid_(?:rsa|dsa|ecdsa|ed25519)\b"],
        none: &[],
    },
    Rule {
        id: "read_env_file",
        why: "a .env file holds secrets; printing it puts them into the transcript (.env.example and the like hold none)",
        all: &[
            r#"(?:^|[\s;|&(`])(?:cat|type|get-content|gc|more|less|head|tail|bat|nl|strings)\s(?:[^|;&]*[\s\\/'"=])?\.env(?:\.[a-z0-9_-]+)?(?:$|[\s'"`;|&)])"#,
        ],
        none: &[r"\.env\.(?:example|sample|template|dist)\b"],
    },
    Rule {
        id: "etc_shadow",
        why: "/etc/shadow holds password hashes",
        all: &[r"/etc/g?shadow\b"],
        none: &[],
    },
    Rule {
        id: "sudo",
        why: "an unreviewed part never needs root",
        all: &[r"\bsudo\b"],
        none: &[],
    },
];

pub(crate) struct Compiled {
    id: &'static str,
    all: Vec<Regex>,
    none: Vec<Regex>,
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
                none: build(r.none).map_err(|e| format!("{}: {e}", r.id))?,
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

/// Every destructive instruction in one file of a community part: one
/// problem per (line, rule). Bytes that are not UTF-8 give nothing here
/// (the allow-list reports `community_file_not_text`).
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
                &format!("rule_table_invalid {e}"),
            )]
        }
    };
    let mut out = Vec::new();
    for (n, line) in text.split('\n').enumerate() {
        let line = line.strip_suffix('\r').unwrap_or(line).to_lowercase();
        let line = line.as_str();
        for rule in rules {
            if rule.all.iter().all(|r| r.is_match(line))
                && !rule.none.iter().any(|r| r.is_match(line))
            {
                out.push(crate::Problem::about(
                    ErrorCode::CommunityCapabilityNotAllowed,
                    REASON,
                    &format!("{} {path}:{}", rule.id, n + 1),
                ));
            }
        }
    }
    out
}
