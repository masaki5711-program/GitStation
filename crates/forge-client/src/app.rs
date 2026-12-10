//! `run`: parse, dispatch, render, map to an exit code. All I/O is injected so
//! tests drive the whole program in-process and assert on stdout and stderr.

use crate::cli::{AuthCommand, Cli, Command, DeviceCommand, GitOperation, SetupArgs};
use crate::config::{Config, Overrides};
use crate::credential;
use crate::error::{ClientError, Exit, Result};
use crate::gitcfg;
use crate::hosting;
use crate::http::{ApiClient, Method};
use crate::registry;
use crate::setup::{self, Slot};
use crate::store::{Token, TokenStore};
use clap::Parser;
use forge_errors::ErrorCode;
use serde_json::{json, Map, Value};
use std::io::{Read, Write};

pub struct Io<'a> {
    pub stdin: &'a mut dyn Read,
    pub stdout: &'a mut dyn Write,
    pub stderr: &'a mut dyn Write,
    pub stdin_tty: bool,
    pub stdout_tty: bool,
}

pub type EnvFn<'a> = &'a dyn Fn(&str) -> Option<String>;

/// Run gstn. `args[0]` is the program name. Returns the process exit code.
pub fn run(args: &[String], env: EnvFn<'_>, exe: &str, io: &mut Io<'_>) -> i32 {
    let json_errors = args.iter().any(|a| a == "--json");
    let result = match Cli::try_parse_from(args) {
        Ok(cli) => dispatch(&cli, env, exe, io),
        Err(e) if only_project_missing(&e) => with_inferred_project(args, env, exe, io),
        Err(e) => {
            if matches!(
                e.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            ) {
                write_out(io, &e.to_string())
            } else {
                Err(ClientError::local(
                    ErrorCode::CliUsageInvalid,
                    format!("reason=args ({})", first_line(&e.to_string())),
                ))
            }
        }
    };
    match result {
        Ok(()) => Exit::Ok.code(),
        Err(e) => {
            let text = if json_errors {
                serde_json::to_string(&e.as_json()).unwrap_or_else(|_| e.human())
            } else {
                e.human()
            };
            // The failure itself is the message; if even stderr is gone there
            // is nowhere left to say so, the exit code still tells.
            if writeln!(io.stderr, "{text}").is_err() {
                return Exit::Other.code();
            }
            e.exit().code()
        }
    }
}

/// clap's answer when the one missing argument is `--project`.
fn only_project_missing(e: &clap::Error) -> bool {
    use clap::error::{ContextKind, ContextValue};
    e.kind() == clap::error::ErrorKind::MissingRequiredArgument
        && matches!(
            e.get(ContextKind::InvalidArg),
            Some(ContextValue::Strings(v)) if v.len() == 1 && v[0].starts_with("--project ")
        )
}

/// Plan 24 P5: a command that needs `--project` and was given none takes
/// the project of the current repository's origin (never a guess: what
/// cannot be decided is FG-CLI-0012…0014).
fn with_inferred_project(
    args: &[String],
    env: EnvFn<'_>,
    exe: &str,
    io: &mut Io<'_>,
) -> Result<()> {
    let with = |id: &str| with_project(args, id);
    // The global options (host, --json) of the command, with a stand-in id.
    let probe = Cli::try_parse_from(with("1")).map_err(|e| {
        ClientError::local(
            ErrorCode::CliUsageInvalid,
            format!("reason=args ({})", first_line(&e.to_string())),
        )
    })?;
    let cfg = config_for(&probe, env)?;
    let api = hosting::client(&probe, env, io)?;
    let found = crate::infer::infer(&cfg, &api, env)?;
    writeln!(
        io.stderr,
        "gstn: project {} (id {}) from git remote origin",
        found.path, found.id
    )
    .map_err(|e| {
        ClientError::local(
            ErrorCode::CliOutputFailed,
            format!("stream=stderr kind={:?}", e.kind()),
        )
    })?;
    let cli = Cli::try_parse_from(with(&found.id.to_string())).map_err(|e| {
        ClientError::local(
            ErrorCode::CliUsageInvalid,
            format!("reason=args ({})", first_line(&e.to_string())),
        )
    })?;
    dispatch(&cli, env, exe, io)
}

/// `args` with `--project <id>`, before a bare `--` (after it, the option
/// would be taken for a positional value).
fn with_project(args: &[String], id: &str) -> Vec<String> {
    let mut a = args.to_vec();
    let at = a
        .iter()
        .skip(1)
        .position(|s| s == "--")
        .map_or(a.len(), |i| i + 1);
    a.splice(at..at, ["--project".to_string(), id.to_string()]);
    a
}

fn first_line(s: &str) -> String {
    s.lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim_start_matches("error: ")
        .to_string()
}

fn write_out(io: &mut Io<'_>, text: &str) -> Result<()> {
    io.stdout
        .write_all(text.as_bytes())
        .and_then(|()| io.stdout.flush())
        .map_err(|e| {
            ClientError::local(
                ErrorCode::CliOutputFailed,
                format!("stream=stdout kind={:?}", e.kind()),
            )
        })
}

pub(crate) fn warn(io: &mut Io<'_>, warnings: &[String]) -> Result<()> {
    for w in warnings {
        writeln!(io.stderr, "warning: {w}").map_err(|e| {
            ClientError::local(
                ErrorCode::CliOutputFailed,
                format!("stream=stderr kind={:?}", e.kind()),
            )
        })?;
    }
    Ok(())
}

/// Keep only `fields` at the top level (of each item for a list).
pub fn project(v: Value, fields: &[String]) -> Value {
    if fields.is_empty() {
        return v;
    }
    let pick = |m: Map<String, Value>| -> Value {
        Value::Object(m.into_iter().filter(|(k, _)| fields.contains(k)).collect())
    };
    match v {
        Value::Object(mut m) => {
            let list_key = ["items", "members", "rules"]
                .into_iter()
                .find(|k| matches!(m.get(*k), Some(Value::Array(_))));
            if let Some((key, Value::Array(items))) =
                list_key.and_then(|k| m.remove(k).map(|v| (k, v)))
            {
                let items = items.into_iter().map(|i| project(i, fields)).collect();
                let mut out = Map::new();
                out.insert(key.to_string(), Value::Array(items));
                for k in ["next_cursor", "next_after", "has_more"] {
                    if let Some(x) = m.remove(k) {
                        out.insert(k.to_string(), x);
                    }
                }
                Value::Object(out)
            } else {
                pick(m)
            }
        }
        Value::Array(a) => Value::Array(a.into_iter().map(|i| project(i, fields)).collect()),
        other @ (Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_)) => other,
    }
}

pub(crate) fn emit(io: &mut Io<'_>, cli: &Cli, value: Value, human: &str) -> Result<()> {
    if cli.json {
        let v = project(value, &cli.fields);
        let text = if io.stdout_tty {
            serde_json::to_string_pretty(&v)
        } else {
            serde_json::to_string(&v)
        }
        .map_err(|_| ClientError::local(ErrorCode::CliResponseInvalid, "reason=serialize"))?;
        write_out(io, &format!("{text}\n"))
    } else {
        write_out(io, &format!("{human}\n"))
    }
}

pub(crate) fn config_for(cli: &Cli, env: EnvFn<'_>) -> Result<Config> {
    Config::load(
        env,
        &Overrides {
            host: cli.host.clone(),
            config_dir: None,
        },
    )
}

fn dispatch(cli: &Cli, env: EnvFn<'_>, exe: &str, io: &mut Io<'_>) -> Result<()> {
    match &cli.command {
        Command::Help { command } => {
            if cli.json {
                let v = registry::help_json(command);
                emit(io, cli, v, "")
            } else {
                let want = command.join(" ");
                match registry::find(&want).filter(|_| !want.is_empty()) {
                    Some(c) => {
                        let mut s = format!("{}\n  {}\n", c.name, c.summary);
                        for a in c.args {
                            s.push_str(&format!("  {:<14} {}\n", a.name, a.description));
                        }
                        for e in c.examples {
                            s.push_str(&format!("  example: {e}\n"));
                        }
                        write_out(io, &s)
                    }
                    None => write_out(io, &registry::help_text()),
                }
            }
        }
        Command::Schema { command } => {
            let want = command.join(" ");
            let Some(c) = registry::find(&want) else {
                let known: Vec<&str> = registry::COMMANDS.iter().map(|c| c.name).collect();
                return Err(ClientError::local(
                    ErrorCode::CliUsageInvalid,
                    format!("reason=unknown_command (known: {})", known.join(", ")),
                ));
            };
            // Always JSON: the point of `schema` is to be read by a machine.
            let v = project(registry::schema_json(c), &cli.fields);
            write_out(
                io,
                &format!("{}\n", serde_json::to_string(&v).unwrap_or_default()),
            )
        }
        Command::Setup(a) => setup_cmd(cli, a, env, exe, io),
        Command::Doctor => crate::doctor::doctor(cli, env, exe, io),
        Command::Install => {
            let plan = crate::self_install::plan_from_env(env, std::path::Path::new(exe), io)?;
            let mut platform = crate::self_install::SystemPlatform { env };
            crate::self_install::install(&plan, &mut platform, io).map(|_| ())
        }
        Command::Auth { command } => auth(cli, command, env, exe, io),
        Command::Device { command } => device(cli, command, env, io),
        Command::Project { command } => hosting::project(cli, command, env, io),
        Command::Group { command } => hosting::group(cli, command, env, io),
        Command::Member { command } => hosting::member(cli, command, env, io),
        Command::ProtectedRef { command } => hosting::protected_ref(cli, command, env, io),
        Command::ApprovalRule { command } => {
            crate::mr_approvals::approval_rule(cli, command, env, io)
        }
        Command::MergeSettings { command } => {
            crate::mr_conditions::merge_settings(cli, command, env, io)
        }
        Command::CodeownersEnforcement { command } => {
            crate::mr_conditions::codeowners(cli, command, env, io)
        }
        Command::MergeRule { command } => {
            crate::mr_conditions::merge_rule_cmd(cli, command, env, io)
        }
        Command::Checks { command } => crate::checks::checks(cli, command, env, io),
        Command::Webhook { command } => crate::webhooks::webhook(cli, command, env, io),
        Command::Mirror { command } => crate::mirror::mirror(cli, command, env, io),
        Command::Pipeline { command } => crate::pipelines::pipeline(cli, command, env, io),
        Command::Queue { command } => crate::merge_queue::queue(cli, command, env, io),
        Command::AutoMerge { command } => crate::auto_merge::auto_merge(cli, command, env, io),
        Command::Llm { command } => crate::llm::llm(cli, command, env, io),
        Command::Autofix { command } => crate::autofix::autofix(cli, command, env, io),
        Command::Integration { command } => crate::integrations::feed(cli, command, env, io),
        Command::IntegrationBinding { command } => {
            crate::integrations::binding(cli, command, env, io)
        }
        Command::Mr { command } => crate::review::mr(cli, command, env, io),
        Command::Conflicts(args) => crate::conflicts::conflicts(cli, args, env, io),
        Command::Spec { command } => crate::specs::spec(cli, command, env, io),
        Command::Doc { command } => crate::doc::doc(cli, command, env, io),
        Command::Ci { command } => crate::ci::ci(cli, command, env, io),
        Command::Agent { command } => crate::agent::agent(cli, command, env, io),
        Command::Part { command } => crate::part::part(cli, command, env, io),
        Command::Edge { command } => crate::edge::edge(cli, command, env, io),
        Command::AiAsset { command } => crate::ai_asset::ai_asset(cli, command, env, io),
        Command::Deploy { command } => crate::deploy::deploy(cli, command, env, io),
        Command::Delegation { command } => crate::deploy::delegation(cli, command, env, io),
        Command::Ops { command } => crate::ops::ops(cli, command, env, io),
        Command::Context { command } => crate::context::context(cli, command, env, io),
        Command::Mcp => crate::mcp::serve(cli, env, io),
        Command::Namespace { command } => hosting::namespace(cli, command, env, io),
        Command::User { command } => hosting::user(cli, command, env, io),
        Command::Token { command } => hosting::token(cli, command, env, io),
        Command::SshKey { command } => hosting::ssh_key(cli, command, env, io),
        Command::Notifications { command } => {
            crate::notifications::notifications(cli, command, env, io)
        }
        Command::Activity { before, limit } => {
            crate::activity::activity(cli, *before, *limit, env, io)
        }
        Command::Search {
            words,
            scope,
            project,
            limit,
            cursor,
        } => crate::search::search(
            cli,
            &crate::search::SearchArgs {
                words,
                scope,
                project: *project,
                limit: *limit,
                cursor: cursor.as_deref(),
            },
            env,
            io,
        ),
        Command::Wiki { command } => crate::wiki::wiki(cli, command, env, io),
        Command::Note { command } => crate::note::note(cli, command, env, io),
        Command::Admin { command } => crate::admin::admin(cli, command, env, io),
        Command::Browse { command } => crate::browse::browse(cli, command, env, io),
        Command::Api(a) => api(cli, a, env, io),
    }
}

pub(crate) fn token_store(cfg: &Config, env: EnvFn<'_>) -> Result<TokenStore> {
    TokenStore::open(&cfg.dir, &env("GSTN_CREDENTIAL_STORE").unwrap_or_default())
}

/// Who `gstn mcp` acts as (plan 24 P5, review: ADR-0017's stop rules hang
/// on an `is_agent` token, so never a person's by default).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AgentToken {
    /// The Claude Code token `gstn setup` stored (`<host>#agent`): an
    /// agent's by construction, renewed on use.
    Stored,
    /// `GSTN_AGENT_TOKEN` (the variable connection-setup writes): checked
    /// with the server (`is_agent`) before the first tool call.
    Environment,
    /// A person's token, only with `GSTN_MCP_ALLOW_PERSONAL=1`.
    Personal,
}

/// The token `gstn mcp` works with, in this order: the stored Claude Code
/// token, else `GSTN_AGENT_TOKEN`, else — only with the explicit opt-in
/// `GSTN_MCP_ALLOW_PERSONAL=1` — the gstn token (`GSTN_TOKEN` or the stored
/// one); otherwise FG-CLI-0016. `GSTN_TOKEN` alone is never used.
pub(crate) fn agent_token(
    cfg: &Config,
    env: EnvFn<'_>,
    io: &mut Io<'_>,
) -> Result<(Token, AgentToken)> {
    let store = token_store(cfg, env)?;
    let key = Slot::Agent.key(&cfg.host_key());
    if let Some(l) = store.load(&key, None)? {
        warn(io, &l.warnings)?;
        let token = renew_on_use(cfg, &store, &l, Slot::Agent, io)?;
        return Ok((token, AgentToken::Stored));
    }
    if let Some(t) = env("GSTN_AGENT_TOKEN").filter(|t| !t.trim().is_empty()) {
        if let Some(l) = store.load(&key, Some(t.trim()))? {
            warn(io, &l.warnings)?;
            return Ok((l.token, AgentToken::Environment));
        }
    }
    if env("GSTN_MCP_ALLOW_PERSONAL").as_deref() == Some("1") {
        warn(
            io,
            &[format!(
                "GSTN_MCP_ALLOW_PERSONAL=1: gstn mcp acts with a person's token for {} (the server treats the agent as that person; run gstn setup for a Claude Code token)",
                cfg.host_key()
            )],
        )?;
        return require_token(cfg, env, io).map(|(t, _)| (t, AgentToken::Personal));
    }
    Err(ClientError::local(
        ErrorCode::CliAgentTokenRequired,
        format!("reason=no_agent_token host={}", cfg.host_key()),
    ))
}

/// Review P5: a `GSTN_AGENT_TOKEN` that the server does not know for an
/// agent's (`GET /api/v1/user` → `is_agent`) is refused (FG-CLI-0016).
pub(crate) fn require_agent(api: &crate::http::ApiClient) -> Result<()> {
    let me = api.request(Method::Get, "/api/v1/user", &[], None)?;
    if me.body.get("is_agent").and_then(Value::as_bool) == Some(true) {
        Ok(())
    } else {
        Err(ClientError::local(
            ErrorCode::CliAgentTokenRequired,
            "reason=not_agent source=GSTN_AGENT_TOKEN",
        )
        .with_request_id(me.request_id))
    }
}

pub(crate) fn require_token(
    cfg: &Config,
    env: EnvFn<'_>,
    io: &mut Io<'_>,
) -> Result<(Token, crate::store::Source)> {
    let store = token_store(cfg, env)?;
    match store.load(&cfg.host_key(), env("GSTN_TOKEN").as_deref())? {
        Some(l) => {
            warn(io, &l.warnings)?;
            let token = renew_on_use(cfg, &store, &l, Slot::Personal, io)?;
            Ok((token, l.source))
        }
        None => Err(ClientError::local(
            ErrorCode::CliNotLoggedIn,
            format!("host={}", cfg.host_key()),
        )),
    }
}

/// Plan 24 P4: a stored PC token that is due is renewed before it is used;
/// a renewal that fails is a warning (FG-CLI-0011) and the command goes on
/// with the current token. A token from `GSTN_TOKEN` is never renewed.
fn renew_on_use(
    cfg: &Config,
    store: &TokenStore,
    l: &crate::store::Loaded,
    slot: Slot,
    io: &mut Io<'_>,
) -> Result<Token> {
    if l.source == crate::store::Source::Env {
        return Ok(l.token.clone());
    }
    let r = setup::renew_if_due(cfg, store, slot, l.token.clone(), setup::now_unix());
    if let Some(p) = &r.problem {
        warn(io, &[setup::warning_text(p)])?;
    }
    Ok(r.token)
}

/// `gstn setup` (plan 24 P4, ADR-0044).
fn setup_cmd(cli: &Cli, a: &SetupArgs, env: EnvFn<'_>, exe: &str, io: &mut Io<'_>) -> Result<()> {
    let cfg = Config::load(
        env,
        &Overrides {
            host: a.server.clone().or_else(|| cli.host.clone()),
            config_dir: None,
        },
    )?;
    let opts = setup::Options {
        device_code: a.device_code,
        client_name: setup::client_name(env, a.name.as_deref())?,
        callback_timeout: setup::CALLBACK_TIMEOUT,
        poll_unit: std::time::Duration::from_secs(1),
    };
    let mut open = |u: &url::Url| setup::open_browser(u, env);
    let (conn, flow) = {
        let stderr = &mut *io.stderr;
        let mut say = |m: &str| {
            writeln!(stderr, "{m}").map_err(|e| {
                ClientError::local(
                    ErrorCode::CliOutputFailed,
                    format!("stream=stderr kind={:?}", e.kind()),
                )
            })
        };
        setup::connect(&cfg, &opts, &mut open, &mut say)?
    };
    let store = token_store(&cfg, env)?;
    let (stored_in, mut warnings) = setup::save_connection(&cfg, &store, &conn)?;
    let host = cfg.host_key();
    if a.server.is_some() {
        if let Some(w) = crate::config::ensure_host(&cfg.dir, &host)? {
            warnings.push(w);
        }
    }
    // gstn already is git's credential helper (`auth git-credential`):
    // register it for this host, as `auth git-credential --install` does.
    let git_key = match gitcfg::install(&cfg, exe, env("GIT_CONFIG_GLOBAL").as_deref()) {
        Ok(done) => Some(done.key),
        Err(e) => {
            warnings.push(format!(
                "git was not set up to use gstn ({}): run gstn auth git-credential --install",
                e.detail().unwrap_or_default()
            ));
            None
        }
    };
    // Plan 24 P5: Claude Code gets `gstn mcp` once, at user scope.
    let claude = env("GSTN_CLAUDE_BIN")
        .filter(|c| !c.is_empty())
        .unwrap_or_else(|| "claude".to_string());
    let mut run_claude = setup::claude_runner(&claude);
    let mcp = match setup::register_mcp(exe, &mut run_claude) {
        setup::McpRegistration::Registered => "registered",
        setup::McpRegistration::ClaudeNotFound => {
            writeln!(
                io.stderr,
                "note: Claude Code (claude) was not found (on Windows the npm build is claude.cmd, which gstn never runs through a shell: set GSTN_CLAUDE_BIN to the path of claude.exe, or run the command yourself). Once it is installed, run: {}",
                setup::mcp_add_command(exe)
            )
            .map_err(|e| {
                ClientError::local(
                    ErrorCode::CliOutputFailed,
                    format!("stream=stderr kind={:?}", e.kind()),
                )
            })?;
            "claude_not_found"
        }
        setup::McpRegistration::Failed(e) => {
            warnings.push(format!(
                "{} — run: {}",
                setup::warning_text(&e),
                setup::mcp_add_command(exe)
            ));
            "failed"
        }
    };
    for var in ["GSTN_TOKEN", "GSTN_AGENT_TOKEN"] {
        if env(var).is_some_and(|v| !v.trim().is_empty()) {
            warnings.push(format!(
                "{var} is set in the environment: remove it (the stored PC tokens renew themselves; an environment token does not)"
            ));
        }
    }
    warn(io, &warnings)?;
    let out = json!({
        "host": host,
        "device_id": conn.device_id,
        "flow": flow,
        "stored_in": stored_in,
        "personal_expires_at": conn.personal.expires_at,
        "agent_expires_at": conn.agent.expires_at,
        "git_config_key": git_key,
        "mcp": mcp,
    });
    emit(
        io,
        cli,
        out,
        &format!(
            "This PC is connected to {host} (device {}). The gstn/git token and the Claude Code token are stored in {stored_in}; gstn renews them before they expire.",
            conn.device_id
        ),
    )
}

/// `gstn setup` with no options, run in-process by the double-click install
/// (`exe` is the installed copy: git and Claude Code are pointed at it).
pub(crate) fn setup_for_install(env: EnvFn<'_>, exe: &str, io: &mut Io<'_>) -> Result<()> {
    let cli = Cli::try_parse_from(["gstn", "setup"])
        .map_err(|e| usage(format!("setup_args ({})", first_line(&e.to_string()))))?;
    let Command::Setup(a) = &cli.command else {
        return Err(usage("setup_args"));
    };
    setup_cmd(&cli, a, env, exe, io)
}

/// `gstn auth rotate`: renew both PC tokens now when they are due.
fn rotate_cmd(cli: &Cli, env: EnvFn<'_>, io: &mut Io<'_>) -> Result<()> {
    let cfg = config_for(cli, env)?;
    let host = cfg.host_key();
    let not_set_up = |why: &str| {
        ClientError::local(
            ErrorCode::CliTokenRotationFailed,
            format!("reason={why} (run gstn setup)"),
        )
    };
    let meta =
        setup::read_meta(&cfg.dir).map_err(|e| not_set_up(&format!("meta_unreadable ({e})")))?;
    if !meta.hosts.contains_key(&host) {
        return Err(not_set_up("not_set_up"));
    }
    let store = token_store(&cfg, env)?;
    let mut rows = Vec::new();
    let mut first: Option<ClientError> = None;
    for slot in Slot::ALL {
        let Some(l) = store.load(&slot.key(&host), None)? else {
            rows.push(json!({"slot": slot.name(), "outcome": "missing", "expires_at": null}));
            first.get_or_insert_with(|| not_set_up(&format!("token_missing slot={}", slot.name())));
            continue;
        };
        warn(io, &l.warnings)?;
        let r = setup::renew_if_due(&cfg, &store, slot, l.token, setup::now_unix());
        rows.push(
            json!({"slot": slot.name(), "outcome": r.outcome.as_str(), "expires_at": r.expires_at}),
        );
        if let Some(p) = r.problem {
            if first.is_some() {
                warn(io, &[setup::warning_text(&p)])?;
            } else {
                first = Some(p);
            }
        }
    }
    let human = rows
        .iter()
        .map(|r| {
            format!(
                "{}: {} (expires {})",
                r["slot"].as_str().unwrap_or_default(),
                r["outcome"].as_str().unwrap_or_default(),
                r["expires_at"].as_str().unwrap_or("-")
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    emit(io, cli, json!({"host": host, "slots": rows}), &human)?;
    first.map_or(Ok(()), Err)
}

const DEVICE_KEYS: [&str; 6] = [
    "id",
    "name",
    "created_at",
    "last_seen_at",
    "revoked_at",
    "active_tokens",
];

/// `gstn device list|revoke`.
fn device(cli: &Cli, cmd: &DeviceCommand, env: EnvFn<'_>, io: &mut Io<'_>) -> Result<()> {
    match cmd {
        DeviceCommand::List => {
            let c = hosting::client(cli, env, io)?;
            let body = hosting::call(&c, Method::Get, "/api/v1/user/devices", &[], None)?;
            let human = hosting::list_human(&body, "items", "-", "", &DEVICE_KEYS);
            emit(io, cli, body, &human)
        }
        DeviceCommand::Revoke { id, yes } => {
            hosting::confirm(*yes, "disconnecting a PC")?;
            let c = hosting::client(cli, env, io)?;
            hosting::call(
                &c,
                Method::Delete,
                &format!("/api/v1/user/devices/{id}"),
                &[],
                None,
            )?;
            emit(
                io,
                cli,
                json!({"id": id, "revoked": true}),
                &format!("Disconnected PC {id}: its tokens no longer work"),
            )
        }
    }
}

fn auth(cli: &Cli, cmd: &AuthCommand, env: EnvFn<'_>, exe: &str, io: &mut Io<'_>) -> Result<()> {
    match cmd {
        AuthCommand::Login { with_token } => {
            if !with_token {
                return Err(ClientError::local(
                    ErrorCode::CliUsageInvalid,
                    "reason=with_token_required (gstn never prompts: pipe the token and pass --with-token)",
                ));
            }
            if io.stdin_tty {
                return Err(ClientError::local(
                    ErrorCode::CliUsageInvalid,
                    "reason=stdin_is_a_terminal (pipe the token: gstn auth login --with-token < token.txt)",
                ));
            }
            let mut raw = String::new();
            io.stdin.take(4097).read_to_string(&mut raw).map_err(|_| {
                ClientError::local(ErrorCode::CliUsageInvalid, "reason=stdin_unreadable")
            })?;
            let token = Token::parse(&raw)?;
            let cfg = config_for(cli, env)?;
            let client = ApiClient::new(&cfg, Some(token.clone()))?;
            // Verify first: a wrong token is never stored.
            let me = client.request(Method::Get, "/api/v1/user", &[], None)?.body;
            let store = token_store(&cfg, env)?;
            let saved = store.save(&cfg.host_key(), &token)?;
            warn(io, &saved.warnings)?;
            let username = me
                .get("username")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let out = json!({
                "host": cfg.host_key(),
                "username": username,
                "is_agent": me.get("is_agent").cloned().unwrap_or(Value::Null),
                "token_scopes": me.get("token_scopes").cloned().unwrap_or(Value::Null),
                "stored_in": saved.backend,
            });
            emit(
                io,
                cli,
                out,
                &format!(
                    "Logged in to {} as {username} (token stored in {})",
                    cfg.host_key(),
                    saved.backend
                ),
            )
        }
        AuthCommand::Rotate => rotate_cmd(cli, env, io),
        AuthCommand::Status => {
            let cfg = config_for(cli, env)?;
            let (token, source) = require_token(&cfg, env, io)?;
            let client = ApiClient::new(&cfg, Some(token))?;
            let me = client.request(Method::Get, "/api/v1/user", &[], None)?.body;
            let get = |k: &str| me.get(k).cloned().unwrap_or(Value::Null);
            let out = json!({
                "host": cfg.host_key(),
                "logged_in": true,
                "user": {
                    "id": get("id"), "username": get("username"), "display_name": get("display_name"),
                    "is_admin": get("is_admin"), "is_agent": get("is_agent"),
                },
                "token_scopes": get("token_scopes"),
                "token_source": source,
            });
            let scopes = get("token_scopes").as_array().map_or_else(
                || "(session)".to_string(),
                |a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                },
            );
            let human = format!(
                "{}\n  user: {} ({})\n  scopes: {scopes}\n  is_agent: {}\n  token from: {}",
                cfg.host_key(),
                get("username").as_str().unwrap_or_default(),
                get("display_name").as_str().unwrap_or_default(),
                get("is_agent"),
                out["token_source"].as_str().unwrap_or_default(),
            );
            emit(io, cli, out, &human)
        }
        AuthCommand::Logout => {
            let cfg = config_for(cli, env)?;
            let d = token_store(&cfg, env)?.delete(&cfg.host_key())?;
            warn(io, &d.warnings)?;
            emit(
                io,
                cli,
                json!({"host": cfg.host_key(), "removed": d.removed}),
                &if d.removed {
                    format!("Logged out of {}", cfg.host_key())
                } else {
                    format!("No stored token for {}", cfg.host_key())
                },
            )
        }
        AuthCommand::GitCredential { install: true, .. } => {
            let cfg = config_for(cli, env)?;
            let done = gitcfg::install(&cfg, exe, env("GIT_CONFIG_GLOBAL").as_deref())?;
            emit(
                io,
                cli,
                json!({"installed": true, "git_config_key": done.key, "helper": done.helper}),
                &format!(
                    "git will use gstn for {} ({} = {})",
                    cfg.host_key(),
                    done.key,
                    done.helper
                ),
            )
        }
        AuthCommand::GitCredential {
            operation: Some(op),
            ..
        } => git_credential(cli, *op, env, io),
        // clap guarantees an operation or --install; reaching here is a bug in
        // the argument definitions, reported as usage rather than a panic.
        AuthCommand::GitCredential {
            operation: None,
            install: false,
        } => Err(ClientError::local(
            ErrorCode::CliUsageInvalid,
            "reason=operation_missing",
        )),
    }
}

fn git_credential(cli: &Cli, op: GitOperation, env: EnvFn<'_>, io: &mut Io<'_>) -> Result<()> {
    let mut raw = String::new();
    io.stdin
        .take(16 * 1024)
        .read_to_string(&mut raw)
        .map_err(|_| ClientError::local(ErrorCode::CliUsageInvalid, "reason=stdin_unreadable"))?;
    let req = credential::parse_request(&raw);
    let cfg = config_for(cli, env)?;
    // Another host: no answer, no lookup, exit 0.
    if !credential::matches_host(&cfg, &req) {
        return Ok(());
    }
    let store = token_store(&cfg, env)?;
    match op {
        GitOperation::Get => {
            let loaded = store.load(&cfg.host_key(), env("GSTN_TOKEN").as_deref())?;
            let token = match &loaded {
                Some(l) => {
                    warn(io, &l.warnings)?;
                    Some(renew_on_use(&cfg, &store, l, Slot::Personal, io)?)
                }
                None => None,
            };
            let answer = credential::answer_get(&cfg, &req, token.as_ref());
            write_out(io, &answer)
        }
        // Tokens are issued in the web UI and stored by `auth login`; what git
        // saw typed is not stored (it could be a mistyped password).
        GitOperation::Store => Ok(()),
        GitOperation::Erase => credential::handle_erase(&cfg, &req, &store).map(|_| ()),
    }
}

// ── api ────────────────────────────────────────────────────────────────

pub(crate) fn usage(reason: impl Into<String>) -> ClientError {
    ClientError::local(
        ErrorCode::CliUsageInvalid,
        format!("reason={}", reason.into()),
    )
}

/// `k=v` (string) or `k:=<json>`.
pub fn parse_field(raw: &str) -> Result<(String, Value)> {
    if let Some((k, v)) = raw.split_once(":=") {
        if k.is_empty() {
            return Err(usage("field_key_empty"));
        }
        let val =
            serde_json::from_str(v).map_err(|_| usage(format!("field_json_invalid (key {k})")))?;
        return Ok((k.to_string(), val));
    }
    match raw.split_once('=') {
        Some((k, v)) if !k.is_empty() => Ok((k.to_string(), Value::String(v.to_string()))),
        _ => Err(usage("field_malformed (expected key=value or key:=json)")),
    }
}

fn query_value(k: &str, v: &Value) -> Result<String> {
    match v {
        Value::String(s) => Ok(s.clone()),
        Value::Number(_) | Value::Bool(_) => Ok(v.to_string()),
        Value::Null | Value::Array(_) | Value::Object(_) => {
            Err(usage(format!("query_value_not_scalar (key {k})")))
        }
    }
}

fn api(cli: &Cli, a: &crate::cli::ApiArgs, env: EnvFn<'_>, io: &mut Io<'_>) -> Result<()> {
    let method = Method::parse(&a.method)
        .ok_or_else(|| usage("method_unknown (GET, POST, PUT, PATCH, DELETE)"))?;
    if a.paginate && method != Method::Get {
        return Err(usage("paginate_needs_get"));
    }
    let fields: Vec<(String, Value)> = a
        .field
        .iter()
        .map(|f| parse_field(f))
        .collect::<Result<_>>()?;
    if a.input.is_some() && !fields.is_empty() {
        return Err(usage("input_and_field_conflict"));
    }
    let as_query = matches!(method, Method::Get | Method::Delete);
    if a.input.is_some() && as_query {
        return Err(usage("input_needs_a_body_method"));
    }
    let mut query = Vec::new();
    let mut body: Option<Value> = None;
    if as_query {
        for (k, v) in &fields {
            query.push((k.clone(), query_value(k, v)?));
        }
    } else if let Some(p) = &a.input {
        let mut text = String::new();
        // Same cap as a response body; over the cap is an error, never a silent cut.
        let limit = crate::http::MAX_BODY_BYTES + 1;
        if p.as_os_str() == "-" {
            io.stdin
                .take(limit)
                .read_to_string(&mut text)
                .map_err(|_| usage("input_unreadable"))?;
        } else {
            std::fs::File::open(p)
                .and_then(|f| f.take(limit).read_to_string(&mut text))
                .map_err(|_| usage(format!("input_unreadable (path {})", p.display())))?;
        }
        if text.len() as u64 > crate::http::MAX_BODY_BYTES {
            return Err(usage("input_too_large (16 MiB at most)"));
        }
        body = Some(serde_json::from_str(&text).map_err(|_| usage("input_not_json"))?);
    } else if !fields.is_empty() {
        body = Some(Value::Object(fields.into_iter().collect()));
    }
    let cfg = config_for(cli, env)?;
    if a.dry_run {
        let client = ApiClient::new(&cfg, None)?;
        let url = client.url_for(&a.path, &query)?;
        let v = json!({"method": method.as_str(), "url": url.as_str(), "body": body, "paginate": a.paginate});
        return write_out(
            io,
            &format!("{}\n", serde_json::to_string(&v).unwrap_or_default()),
        );
    }
    // `api` works without a login for public routes (/healthz); with one, the
    // token is attached. A stored-token read failure is a warning, not a stop.
    let store = token_store(&cfg, env)?;
    let token = match store.load(&cfg.host_key(), env("GSTN_TOKEN").as_deref()) {
        Ok(Some(l)) => {
            warn(io, &l.warnings)?;
            Some(l.token)
        }
        Ok(None) => None,
        Err(e) => {
            warn(
                io,
                &[e.detail()
                    .unwrap_or("credential store unavailable")
                    .to_string()],
            )?;
            None
        }
    };
    let client = ApiClient::new(&cfg, token)?;
    let res = if a.paginate {
        client.get_all_pages(&a.path, &query)?
    } else {
        client.request(method, &a.path, &query, body.as_ref())?
    };
    if res.body.is_null() {
        return Ok(());
    }
    let v = project(res.body, &cli.fields);
    let text = if io.stdout_tty {
        serde_json::to_string_pretty(&v)
    } else {
        serde_json::to_string(&v)
    }
    .map_err(|_| ClientError::local(ErrorCode::CliResponseInvalid, "reason=serialize"))?;
    write_out(io, &format!("{text}\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn the_inferred_project_goes_before_a_bare_double_dash() {
        assert_eq!(
            with_project(&argv(&["gstn", "merge-settings", "show"]), "42"),
            argv(&["gstn", "merge-settings", "show", "--project", "42"])
        );
        assert_eq!(
            with_project(&argv(&["gstn", "api", "x", "--", "--y"]), "42"),
            argv(&["gstn", "api", "x", "--project", "42", "--", "--y"])
        );
        assert_eq!(
            with_project(&argv(&["--", "a"]), "1"),
            argv(&["--", "a", "--project", "1"]),
            "argv[0] is the program"
        );
    }
}
