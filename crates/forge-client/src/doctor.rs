//! `gstn doctor` (plan 24 P6): this PC's connection checked in one command,
//! read-only — it never renews, stores or registers anything. Each check is
//! `ok`, `warn`, `fail` or `skip` with a one-line detail and, when not ok,
//! the fix (runbook `pc-connection`). Any `fail` is FG-CLI-0018 (exit 1)
//! after the report. Never prints a token.

use std::io::ErrorKind;

use forge_errors::ErrorCode;
use serde_json::{json, Value};

use crate::app::{config_for, emit, token_store, EnvFn, Io};
use crate::cli::Cli;
use crate::config::Config;
use crate::error::{sanitize, ClientError, Result};
use crate::http::{ApiClient, Method};
use crate::setup::{self, Meta, Slot};
use crate::store::{Source, Token, TokenStore};

const SETUP_FIX: &str = "run gstn setup";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Ok,
    Warn,
    Fail,
    Skip,
}

impl Status {
    fn name(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Fail => "fail",
            Self::Skip => "skip",
        }
    }
}

struct Check {
    name: &'static str,
    status: Status,
    detail: String,
    fix: Option<String>,
}

fn check(name: &'static str, status: Status, detail: impl Into<String>) -> Check {
    Check {
        name,
        status,
        detail: detail.into(),
        fix: None,
    }
}

impl Check {
    fn fix(mut self, fix: impl Into<String>) -> Self {
        self.fix = Some(fix.into());
        self
    }
}

fn error_line(e: &ClientError) -> String {
    format!("{}: {}", e.code_id(), e.user_message())
}

/// A stored token's expiry from devices.toml (written by `gstn setup`).
fn expiry(meta: &Meta, host: &str, slot: Slot, token: &Token, now: i64) -> (Status, String) {
    let Some(sm) = meta.hosts.get(host).map(|d| d.slot(slot)) else {
        return (
            Status::Warn,
            "stored, but not by gstn setup: no expiry known and never renewed".to_string(),
        );
    };
    if sm.fingerprint != setup::fingerprint(token) {
        return (
            Status::Warn,
            "stored, but not the token gstn setup stored (auth login?): never renewed".to_string(),
        );
    }
    if let Some(reason) = &sm.needs_setup {
        return (
            Status::Fail,
            format!("renewal refused for good (FG-CLI-0011 reason={reason})"),
        );
    }
    let Some(at) = setup::parse_utc(&sm.expires_at) else {
        return (
            Status::Fail,
            "the expiry in devices.toml is unreadable".to_string(),
        );
    };
    let left = at - now;
    if left <= 0 {
        (Status::Fail, format!("expired at {}", sm.expires_at))
    } else if left < i64::try_from(setup::ROTATE_WHEN_LEFT_SECS).unwrap_or(i64::MAX) {
        (
            Status::Warn,
            format!(
                "expires at {} (renewed on the next use, or gstn auth rotate)",
                sm.expires_at
            ),
        )
    } else {
        (Status::Ok, format!("expires at {}", sm.expires_at))
    }
}

fn source_name(s: Source) -> &'static str {
    match s {
        Source::Env => "environment",
        Source::Keyring => "OS credential store",
        Source::File => "file",
    }
}

struct Tokens {
    personal: Option<Token>,
    agent: Option<Token>,
}

fn token_checks(
    cfg: &Config,
    store: &TokenStore,
    env: EnvFn<'_>,
    out: &mut Vec<Check>,
) -> Result<Tokens> {
    let host = cfg.host_key();
    let meta = setup::read_meta(&cfg.dir).unwrap_or_default();
    let now = setup::now_unix();

    let personal = store.load(&Slot::Personal.key(&host), env("GSTN_TOKEN").as_deref())?;
    out.push(match &personal {
        None => check(
            "personal_token",
            Status::Fail,
            "no gstn/git token is stored",
        )
        .fix(SETUP_FIX),
        Some(l) if l.source == Source::Env => check(
            "personal_token",
            Status::Warn,
            "from GSTN_TOKEN (never renewed)",
        ),
        Some(l) => {
            let (status, detail) = expiry(&meta, &host, Slot::Personal, &l.token, now);
            let c = check(
                "personal_token",
                status,
                format!("{}; {detail}", source_name(l.source)),
            );
            if status == Status::Ok {
                c
            } else {
                c.fix(SETUP_FIX)
            }
        }
    });

    let stored = store.load(&Slot::Agent.key(&host), None)?;
    let agent = match stored {
        Some(l) => {
            let (status, detail) = expiry(&meta, &host, Slot::Agent, &l.token, now);
            let c = check(
                "agent_token",
                status,
                format!("{}; {detail}", source_name(l.source)),
            );
            out.push(if status == Status::Ok {
                c
            } else {
                c.fix(SETUP_FIX)
            });
            Some(l.token)
        }
        None => match env("GSTN_AGENT_TOKEN").filter(|t| !t.trim().is_empty()) {
            Some(t) => {
                let l = store.load(&Slot::Agent.key(&host), Some(t.trim()))?;
                out.push(
                    check(
                        "agent_token",
                        Status::Warn,
                        "from GSTN_AGENT_TOKEN (never renewed)",
                    )
                    .fix(SETUP_FIX),
                );
                l.map(|l| l.token)
            }
            None => {
                out.push(
                    check(
                        "agent_token",
                        Status::Fail,
                        "no Claude Code token is stored: gstn mcp refuses to start (FG-CLI-0016)",
                    )
                    .fix(SETUP_FIX),
                );
                None
            }
        },
    };

    let set: Vec<&str> = ["GSTN_TOKEN", "GSTN_AGENT_TOKEN"]
        .into_iter()
        .filter(|v| env(v).is_some_and(|x| !x.trim().is_empty()))
        .collect();
    out.push(if set.is_empty() {
        check("environment", Status::Ok, "no token in the environment")
    } else {
        check(
            "environment",
            Status::Warn,
            format!(
                "{} set: an environment token is never renewed",
                set.join(", ")
            ),
        )
        .fix(format!(
            "remove {} from the user environment once gstn setup has run",
            set.join(" and ")
        ))
    });
    Ok(Tokens {
        personal: personal.map(|l| l.token),
        agent,
    })
}

fn whoami(cfg: &Config, token: &Token) -> Result<Value> {
    let api = ApiClient::new(cfg, Some(token.clone()))?; // clone: the client owns one
    Ok(api.request(Method::Get, "/api/v1/user", &[], None)?.body)
}

fn server_checks(cfg: &Config, t: &Tokens, out: &mut Vec<Check>) -> Result<()> {
    out.push(match &t.personal {
        None => check("server", Status::Skip, "no gstn/git token"),
        Some(token) => match whoami(cfg, token) {
            Ok(me) => check(
                "server",
                Status::Ok,
                format!(
                    "the gstn/git token is {}'s",
                    sanitize(me["username"].as_str().unwrap_or("?"))
                ),
            ),
            Err(e) => check("server", Status::Fail, error_line(&e)).fix(SETUP_FIX),
        },
    });
    out.push(match &t.agent {
        None => check("agent_server", Status::Skip, "no Claude Code token"),
        Some(token) => match whoami(cfg, token) {
            Ok(me) if me["is_agent"] == json!(true) => check(
                "agent_server",
                Status::Ok,
                format!(
                    "the Claude Code token is the agent {}",
                    sanitize(me["username"].as_str().unwrap_or("?"))
                ),
            ),
            Ok(_) => check(
                "agent_server",
                Status::Fail,
                "FG-CLI-0016: the Claude Code token is a person's, not an agent's",
            )
            .fix(SETUP_FIX),
            Err(e) => check("agent_server", Status::Fail, error_line(&e)).fix(SETUP_FIX),
        },
    });
    Ok(())
}

/// `claude mcp get gitstation` through `run` (argv, no shell).
fn mcp_check(exe_hint: &str, run: &mut setup::ClaudeRun<'_>) -> Check {
    let add = setup::mcp_add_command(exe_hint);
    match run(&["mcp", "get", setup::MCP_NAME]) {
        Ok(Some(0)) => check("mcp", Status::Ok, "gstn mcp is registered with Claude Code"),
        Ok(Some(_)) => check(
            "mcp",
            Status::Warn,
            "Claude Code has no gitstation MCP server",
        )
        .fix(format!("run gstn setup, or: {add}")),
        Ok(None) => check("mcp", Status::Warn, "claude did not answer in time"),
        Err(e) if e.kind() == ErrorKind::NotFound => check(
            "mcp",
            Status::Warn,
            "Claude Code (claude) was not found (GSTN_CLAUDE_BIN names another path)",
        )
        .fix(format!("once Claude Code is installed: {add}")),
        Err(e) => check(
            "mcp",
            Status::Warn,
            format!("claude could not be started ({:?})", e.kind()),
        ),
    }
}

fn origin_check(cfg: &Config, t: &Tokens, env: EnvFn<'_>) -> Result<Check> {
    let Some(token) = t.personal.as_ref().or(t.agent.as_ref()) else {
        return Ok(check(
            "origin",
            Status::Skip,
            "no token to ask the server with",
        ));
    };
    let api = ApiClient::new(cfg, Some(token.clone()))?; // clone: the client owns one
    Ok(match crate::infer::infer(cfg, &api, env) {
        Ok(found) => check(
            "origin",
            Status::Ok,
            format!("this folder is project {} (id {})", found.path, found.id),
        ),
        Err(e)
            if e.code_id() == ErrorCode::CliProjectNotInferred.id()
                && e.detail().is_some_and(|d| {
                    d.contains("reason=not_a_git_repository") || d.contains("reason=no_origin")
                }) =>
        {
            check(
                "origin",
                Status::Skip,
                "this folder is not a clone with an origin",
            )
        }
        Err(e) => check("origin", Status::Warn, error_line(&e))
            .fix("pass --project, or fix the remote (runbook pc-connection)"),
    })
}

/// `gstn doctor`.
pub fn doctor(cli: &Cli, env: EnvFn<'_>, exe: &str, io: &mut Io<'_>) -> Result<()> {
    let cfg = config_for(cli, env)?;
    let mut checks = vec![check(
        "host",
        Status::Ok,
        format!("{} (config {})", cfg.host_key(), cfg.dir.display()),
    )];
    let store = token_store(&cfg, env)?;
    let tokens = token_checks(&cfg, &store, env, &mut checks)?;
    server_checks(&cfg, &tokens, &mut checks)?;
    let claude = env("GSTN_CLAUDE_BIN")
        .filter(|c| !c.is_empty())
        .unwrap_or_else(|| "claude".to_string());
    let mut run = setup::claude_runner(&claude);
    checks.push(mcp_check(exe, &mut run));
    checks.push(origin_check(&cfg, &tokens, env)?);

    let failed: Vec<&str> = checks
        .iter()
        .filter(|c| c.status == Status::Fail)
        .map(|c| c.name)
        .collect();
    let list: Vec<Value> = checks
        .iter()
        .map(|c| {
            let mut v = json!({"name": c.name, "status": c.status.name(), "detail": c.detail});
            if let Some(f) = &c.fix {
                v["fix"] = json!(f);
            }
            v
        })
        .collect();
    let human: Vec<String> = checks
        .iter()
        .map(|c| {
            let mut line = format!("[{}] {}: {}", c.status.name(), c.name, c.detail);
            if let Some(f) = &c.fix {
                line.push_str(&format!("\n       fix: {f}"));
            }
            line
        })
        .collect();
    let out = json!({"host": cfg.host_key(), "ok": failed.is_empty(), "checks": list});
    emit(io, cli, out, &human.join("\n"))?;
    if failed.is_empty() {
        Ok(())
    } else {
        Err(ClientError::local(
            ErrorCode::CliDoctorProblemsFound,
            format!("reason=checks_failed checks={}", failed.join(",")),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_registration_is_read_from_claude() {
        let mut registered = |a: &[&str]| -> std::io::Result<Option<i32>> {
            assert_eq!(a, ["mcp", "get", "gitstation"]);
            Ok(Some(0))
        };
        assert_eq!(mcp_check("gstn", &mut registered).status, Status::Ok);
        let mut missing = |_: &[&str]| -> std::io::Result<Option<i32>> { Ok(Some(1)) };
        let c = mcp_check("gstn", &mut missing);
        assert_eq!(c.status, Status::Warn);
        assert!(c
            .fix
            .unwrap_or_default()
            .contains("claude mcp add --scope user gitstation"));
        let mut absent =
            |_: &[&str]| -> std::io::Result<Option<i32>> { Err(ErrorKind::NotFound.into()) };
        assert_eq!(mcp_check("gstn", &mut absent).status, Status::Warn);
    }
}
