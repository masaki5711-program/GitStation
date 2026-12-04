//! Typed configuration. Layers, lowest first: built-in defaults ← TOML file
//! (`--config` / `FORGE_CONFIG`) ← environment ← command-line flags (applied
//! by the caller). The environment name of a key is derived from it:
//! `database.write_max_connections` ↔ `FORGE_DATABASE_WRITE_MAX_CONNECTIONS`.
//!
//! Every problem is `FG-SYS-0002` with `config_key` and `reason`, detected at
//! load time. Unknown, renamed and empty keys fail (a typo never silently
//! becomes a default); the database password comes only from
//! `database.password_file` and is never printed (ADR-0013).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use forge_errors::{ErrorCode, ForgeError};

// Plan 16 A3: `agent.*`.
mod agent;
mod api;
mod audit;
mod auth;
// M4 C6: `ci.*`.
mod ci;
mod database;
// ADR-0021 amendment 2026-12-02: the PFS portal's members, pre-provisioned.
mod directory;
// M4 C11: `deploy.*`.
mod deploy;
// `clients.*`: the distributed `gstn` binaries.
mod clients;
// M3 I1c: `feed.*`.
mod feed;
mod git_http;
// M4 C13: `git.ssh.*` (ADR-0033).
pub mod git_ssh;
// `git.pack.*`: the memory caps of pack-heavy git.
mod git_pack;
mod hosting;
mod keys;
// Plan 19 L5-3: `llm.*` (the local LLM gateway, ADR-0039).
pub mod llm;
// Plan 23: `llm.translate.*` (the content translation, ADR-0043).
pub mod llm_translate;
mod maintenance;
// Plan 18 S3: `auto_merge.*` (the auto-merge worker's safety-net period).
mod auto_merge;
// Plan 18 S2: `jobs.*` (the idle job runner's safety-net period).
mod jobs;
// Plan 18 S1: `merge_queue.*` (the train lint's budget).
mod merge_queue;
// ── M3 O1: `backup.*` ──
pub mod backup;
// ── end M3 O1 ──
// ── M3 O2: `mirror.*` ──
pub mod mirror;
// ── end M3 O2 ──
// ── M3 N1: `notify.*` ──
mod notify;
// ADR-0036: the PFS portal's widgets and news.
mod portal;
// ADR-0038 §1: the copy of the PFS organisation master.
mod org;
// ── end M3 N1 ──
mod review;
mod secret;
mod server_limits;
mod tls;
mod web;
// ── M3 I2 ──
mod webhook;
// ── end M3 I2 ──

pub use agent::AgentConfig;
pub use api::ApiConfig;
pub(crate) use audit::decode_hex;
pub use audit::{AuditConfig, SealKey, SealKeys};
pub use auth::{AuthConfig, OidcClaimsSource, OidcConfig, OidcSigningAlg};
pub use auto_merge::AutoMergeConfig;
pub use backup::{BackupConfig, BackupKey};
pub use ci::{CiConfig, GpuEvalPolicy};
pub use clients::{ClientsConfig, DIR_KEY as CLIENTS_DIR_KEY};
pub use database::{DatabaseConfig, PrivilegedMember, PRIVILEGED_ROLES};
pub use deploy::{DeployConfig, SSH_KEY_FILE_KEY as DEPLOY_SSH_KEY_FILE_KEY};
pub use directory::DirectoryConfig;
pub use feed::{FeedConfig, REQUIRE_SINK_COMPARE_KEY};
pub use git_http::{GitHttpConfig, FETCH_REQUEST_MAX_LIMIT};
pub use git_pack::GitPackConfig;
pub use git_ssh::GitSshConfig;
pub use hosting::HostingConfig;
pub use jobs::JobsConfig;
pub use keys::{Key, Kind, KEYS};
pub use llm::LlmConfig;
pub use maintenance::{MaintenanceConfig, MaintenanceWindow};
pub use merge_queue::MergeQueueConfig;
pub use mirror::{CredentialProblem, MirrorConfig};
pub use notify::{valid_mailbox, NotifyConfig, SmtpConfig, SmtpTls};
pub use org::OrgConfig;
pub use portal::PortalConfig;
pub use review::ReviewConfig;
pub(crate) use secret::read_secret_text;
pub use secret::{DatabaseUrl, Secret};
pub use server_limits::ServerLimitsConfig;
pub use tls::TlsMode;
pub use web::{BaseUrl, WebConfig};
pub use webhook::WebhookConfig;

/// Environment prefixes owned by the configuration: an unknown variable
/// under one of them is a typo. Other `FORGE_*` variables (for example the
/// ones forge passes to git hooks) are not configuration and are ignored.
const NAMESPACES: &[&str] = &[
    "FORGE_SERVER_",
    "FORGE_STORAGE_",
    "FORGE_DATABASE_",
    "FORGE_API_",
    "FORGE_AUDIT_",
    "FORGE_GIT_",
    "FORGE_HOSTING_",
    // M3 R2: `review.*`.
    "FORGE_REVIEW_",
    // `clients.*`.
    "FORGE_CLIENTS_",
    // M3 I1c: `feed.*`.
    "FORGE_FEED_",
    // M3 O3: `maintenance.*`.
    "FORGE_MAINTENANCE_",
    // Plan 18 S3: `auto_merge.*`.
    "FORGE_AUTO_MERGE_",
    // Plan 18 S2: `jobs.*`.
    "FORGE_JOBS_",
    // Plan 18 S1: `merge_queue.*`.
    "FORGE_MERGE_QUEUE_",
    // M3 N1: `notify.*`.
    "FORGE_NOTIFY_",
    // M2 MR3 / MR4 (ADR-0021 §12): `web.*` and `auth.oidc.*`.
    "FORGE_WEB_",
    "FORGE_AUTH_",
    // M3 O2: `mirror.*`.
    "FORGE_MIRROR_",
    // M3 O1: `backup.*`.
    "FORGE_BACKUP_",
    // M4 C6: `ci.*`.
    "FORGE_CI_",
    // M4 C11: `deploy.*`.
    "FORGE_DEPLOY_",
    // Plan 16 A3: `agent.*`.
    "FORGE_AGENT_",
    // Plan 19 L5-3: `llm.*`.
    "FORGE_LLM_",
];

/// Variables that used to be configuration: setting one fails instead of
/// being ignored (old name, new name).
const RENAMED: &[(&str, &str)] = &[
    ("FORGE_BIND", "FORGE_SERVER_BIND"),
    // Split into a write and a read pool (ADR-0018 §2).
    (
        "FORGE_DATABASE_MAX_CONNECTIONS",
        "FORGE_DATABASE_WRITE_MAX_CONNECTIONS",
    ),
];

/// The environment variable of a configuration key.
pub fn env_name(key: &str) -> String {
    format!("FORGE_{}", key.replace('.', "_").to_ascii_uppercase())
}

fn invalid(config_key: &str, reason: &'static str) -> ForgeError {
    ForgeError::new(ErrorCode::ConfigInvalid)
        .with_context("config_key", config_key)
        .with_context("reason", reason)
}

/// A snapshot of the `FORGE_*` environment variables. `Debug` shows the
/// names only: a value may be a URL or a path an operator considers private.
#[derive(Default)]
pub struct Env {
    vars: BTreeMap<String, String>,
}

impl std::fmt::Debug for Env {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_set().entries(self.vars.keys()).finish()
    }
}

impl Env {
    pub fn from_pairs<'a>(pairs: impl IntoIterator<Item = (&'a str, &'a str)>) -> Self {
        Self {
            vars: pairs
                .into_iter()
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .collect(),
        }
    }

    /// Read the process environment. A non-UTF-8 value of a configuration
    /// variable is an error, not an absent value.
    pub fn from_process() -> Result<Self, ForgeError> {
        let mut vars = BTreeMap::new();
        for (name, value) in std::env::vars_os() {
            // Configuration names are ASCII; a non-UTF-8 name is not ours.
            let Some(name) = name.to_str().filter(|n| n.starts_with("FORGE_")) else {
                continue;
            };
            match value.into_string() {
                Ok(value) => {
                    vars.insert(name.to_owned(), value);
                }
                Err(_) if is_config_env(name) => return Err(invalid(name, "not_unicode")),
                // Not configuration (see NAMESPACES): nothing reads it here.
                Err(_) => {}
            }
        }
        Ok(Self { vars })
    }
}

fn is_config_env(name: &str) -> bool {
    NAMESPACES.iter().any(|ns| name.starts_with(ns)) || RENAMED.iter().any(|(old, _)| *old == name)
}

#[derive(Debug)]
pub struct Config {
    pub server: ServerConfig,
    pub storage: StorageConfig,
    pub database: DatabaseConfig,
    /// `api.*` (the cursor keys, M1 phase 8b MR6).
    pub api: ApiConfig,
    pub audit: AuditConfig,
    /// `git.http.*` (Smart HTTP limits, M1 phase 9 MR3).
    pub git_http: GitHttpConfig,
    /// `git.ssh.*` (the SSH git transport, M4 C13, ADR-0033).
    pub git_ssh: GitSshConfig,
    /// `git.pack.*` (the memory caps of pack-heavy git: delta window,
    /// threads, base cache, pack mappings).
    pub git_pack: GitPackConfig,
    /// `hosting.*` (the deletion grace period, D5 MR3; the purge period, D5 MR4).
    pub hosting: HostingConfig,
    /// `review.*` (the mergeability fan-out cap, M3 R2).
    pub review: ReviewConfig,
    /// `jobs.*` (the idle job runner's safety-net period, plan 18 S2).
    pub jobs: JobsConfig,
    /// `merge_queue.*` (the train lint's budget, plan 18 S1; how the
    /// queue's turns wait, plan 18 S3).
    pub merge_queue: MergeQueueConfig,
    /// `auto_merge.*` (the auto-merge worker's safety-net period, plan 18 S3).
    pub auto_merge: AutoMergeConfig,
    /// `clients.*` (the distributed `gstn` binaries).
    pub clients: ClientsConfig,
    /// `feed.*` (the integrations' event feed, M3 I1c).
    pub feed: FeedConfig,
    /// `maintenance.*` (the repository maintenance, M3 O3).
    pub maintenance: MaintenanceConfig,
    /// `notify.*` (e-mail notifications, M3 N1).
    pub notify: NotifyConfig,
    /// `web.*` (the base URL, the session keys and lifetimes, M2 MR3).
    pub web: WebConfig,
    /// `auth.oidc.*` (the browser sign-in, M2 MR4).
    pub auth: AuthConfig,
    /// `webhook.*` (the targets, the secret keys and the CA, M3 I2).
    pub webhook: WebhookConfig,
    /// `mirror.*` (the push mirror to GitLab, M3 O2).
    pub mirror: MirrorConfig,
    /// `backup.*` (forge backup / restore, M3 O1).
    pub backup: BackupConfig,
    /// `ci.*` (the CI variables' keys, M4 C6).
    pub ci: CiConfig,
    /// `deploy.*` (deployments over SSH, M4 C11).
    pub deploy: DeployConfig,
    /// `portal.*` (the PFS portal's widgets and news, ADR-0036).
    pub portal: PortalConfig,
    /// `org.*` (the PFS organisation master's copy, ADR-0038 §1).
    pub org: OrgConfig,
    /// `agent.*` (the agent marketplace's signing keys, plan 16 A3).
    pub agent: AgentConfig,
    /// `llm.*` (the local LLM gateway, plan 19 L5-3, ADR-0039).
    pub llm: LlmConfig,
}

impl Config {
    /// Rules across sections: a server read-idle timeout shorter than the
    /// git idle timeout would cut a slow Smart HTTP body before git's own
    /// (documented) idle limit.
    fn validate_across(self) -> Result<Self, ForgeError> {
        // ADR-0021 amendment 2026-12-02: the directory links like the sign-in.
        self.auth.directory.check_oidc(self.auth.oidc.as_ref())?;
        // ADR-0038 §1: the org master is read from the portal's registry.
        self.org.check_registry(
            self.portal.registry_url.as_deref(),
            self.portal.ca_file.is_some(),
        )?;
        if self.server.limits.read_idle_timeout < self.git_http.idle_timeout {
            return Err(invalid(
                "server.read_idle_timeout_ms",
                "below_git_idle_timeout",
            ));
        }
        // M4 C13: an SSH connection idle for git's own idle limit must not
        // be closed by SSH first.
        if self.git_ssh.inactivity_timeout < self.git_http.idle_timeout {
            return Err(invalid(
                "git.ssh.inactivity_timeout_ms",
                "below_git_idle_timeout",
            ));
        }
        // ... nor a connection's lifetime end a git operation within its own
        // total timeout.
        if self.git_ssh.max_connection < self.git_http.timeout {
            return Err(invalid("git.ssh.max_connection_ms", "below_git_timeout"));
        }
        Ok(self)
    }

    /// The storage root; required by commands that touch repositories.
    pub fn storage_root(&self) -> Result<&Path, ForgeError> {
        self.storage
            .root
            .as_deref()
            .ok_or_else(|| invalid("storage.root", "missing"))
    }
}

#[derive(Debug)]
pub struct ServerConfig {
    /// `host:port`, validated at load time.
    pub bind: String,
    /// `server.*` connection limits (M1 phase 9 MR0).
    pub limits: ServerLimitsConfig,
    /// `server.trusted_proxies`: comma-separated addresses or CIDRs of the
    /// reverse proxies in front of forge (default: none). Only a request
    /// whose socket peer is one of them has its `X-Forwarded-For` read
    /// (the client is the rightmost address that is not a trusted proxy);
    /// from any other peer the header is ignored (ADR-0016 §9, ADR-0044 §9).
    pub trusted_proxies: Vec<crate::deploy::IpNet>,
}

#[derive(Debug)]
pub struct StorageConfig {
    pub root: Option<PathBuf>,
}

/// Load the configuration from the optional file and the environment.
pub fn load(file: Option<&Path>, env: &Env) -> Result<Config, ForgeError> {
    let mut values = match file {
        Some(path) => read_file(path)?,
        None => BTreeMap::new(),
    };
    for (name, value) in &env.vars {
        if let Some((_, new)) = RENAMED.iter().find(|(old, _)| old == name) {
            return Err(invalid(name, "renamed").with_context("renamed_to", new));
        }
        match KEYS.iter().find(|k| k.env == name) {
            Some(k) => {
                values.insert(k.key, value.as_str().into());
            }
            None if is_config_env(name) => return Err(invalid(name, "unknown_env")),
            None => {}
        }
    }
    build(&values)
}

/// Flatten `[section] key = value` into `section.key → text`.
fn read_file(path: &Path) -> Result<BTreeMap<&'static str, String>, ForgeError> {
    let text = std::fs::read_to_string(path).map_err(|e| {
        invalid("config_file", "unreadable")
            .with_context("path", path.display())
            .with_source(e)
    })?;
    // The TOML error text quotes the offending line, which may hold a
    // secret: only its position is kept.
    let table: toml::Table = text.parse().map_err(|e: toml::de::Error| {
        let (line, column) = position(&text, e.span().map_or(0, |s| s.start));
        invalid("config_file", "parse")
            .with_context("path", path.display())
            .with_context("line", line)
            .with_context("column", column)
    })?;
    let mut values = BTreeMap::new();
    for (section, body) in &table {
        let Some(body) = body.as_table() else {
            return Err(invalid(section, "unknown_key"));
        };
        flatten(section, body, &mut values)?;
    }
    Ok(values)
}

/// `[section] key = value` and `[section.sub] key = value` (`git.http.*`)
/// into `section[.sub].key → text`. A table is accepted only where some key
/// continues below it.
fn flatten(
    prefix: &str,
    body: &toml::Table,
    values: &mut BTreeMap<&'static str, String>,
) -> Result<(), ForgeError> {
    for (name, value) in body {
        let full = format!("{prefix}.{name}");
        if let toml::Value::Table(sub) = value {
            let below = format!("{full}.");
            if !KEYS.iter().any(|k| k.key.starts_with(&below)) {
                return Err(invalid(&full, "unknown_key"));
            }
            flatten(&full, sub, values)?;
            continue;
        }
        let Some(k) = KEYS.iter().find(|k| k.key == full) else {
            return Err(invalid(&full, "unknown_key"));
        };
        let text = match value {
            toml::Value::String(s) => s.as_str().into(),
            toml::Value::Integer(i) if k.kind == Kind::Number => i.to_string(),
            toml::Value::Boolean(b) if k.kind == Kind::Bool => b.to_string(),
            toml::Value::Integer(_)
            | toml::Value::Float(_)
            | toml::Value::Boolean(_)
            | toml::Value::Datetime(_)
            | toml::Value::Array(_)
            | toml::Value::Table(_) => return Err(invalid(k.key, "invalid")),
        };
        values.insert(k.key, text);
    }
    Ok(())
}

/// 1-based line and column of a byte offset.
fn position(text: &str, offset: usize) -> (usize, usize) {
    let before = text.get(..offset).unwrap_or(text);
    let line = before.matches('\n').count() + 1;
    let column = before.rsplit('\n').next().map_or(0, |l| l.chars().count()) + 1;
    (line, column)
}

fn build(values: &BTreeMap<&'static str, String>) -> Result<Config, ForgeError> {
    let get = |key: &str| values.get(key).map(String::as_str);
    // A set-but-empty value (an exported, unfilled template variable) is an
    // error, never "unset".
    let text = |key: &'static str| match get(key).map(str::trim) {
        Some("") => Err(invalid(key, "empty")),
        other => Ok(other),
    };

    let bind = text("server.bind")?.unwrap_or("127.0.0.1:8080");
    if !valid_bind(bind) {
        return Err(invalid("server.bind", "invalid"));
    }
    let url = |key: &'static str| text(key)?.map(|u| DatabaseUrl::parse(key, u)).transpose();
    let password = |key: &'static str| {
        text(key)?
            .map(|p| secret::read_password(key, Path::new(p)))
            .transpose()
    };
    let password_path = |key: &'static str| {
        text(key)?
            .map(|p| database::password_path(key, p))
            .transpose()
    };
    let privileged_members = match text("database.privileged_members")? {
        Some(list) => database::privileged_members("database.privileged_members", list)?,
        None => Vec::new(),
    };

    let tls_mode = match text("database.tls_mode")? {
        Some(t) => TlsMode::parse(t).ok_or_else(|| invalid("database.tls_mode", "invalid"))?,
        None => TlsMode::VerifyFull,
    };
    let tls_allow_unverified = match text("database.tls_allow_unverified")? {
        None | Some("false") => false,
        Some("true") => true,
        Some(_) => return Err(invalid("database.tls_allow_unverified", "invalid")),
    };
    let tls_root_cert = text("database.tls_root_cert")?.map(PathBuf::from);
    if tls_root_cert.as_deref().is_some_and(|p| !p.is_absolute()) {
        return Err(invalid("database.tls_root_cert", "not_absolute"));
    }

    let write_max_connections = positive(get, "database.write_max_connections", 10)?;
    let read_max_connections = positive(get, "database.read_max_connections", 10)?;
    let min_connections = unsigned(get, "database.min_connections", 0)?;
    if min_connections > write_max_connections.min(read_max_connections) {
        return Err(invalid("database.min_connections", "above_max"));
    }

    Config {
        server: ServerConfig {
            bind: bind.to_owned(),
            limits: server_limits(get)?,
            trusted_proxies: trusted_proxies(text("server.trusted_proxies")?)?,
        },
        storage: StorageConfig {
            root: text("storage.root")?.map(PathBuf::from),
        },
        database: DatabaseConfig {
            url: url("database.url")?,
            password: password("database.password_file")?,
            migrate_url: url("database.migrate_url")?,
            migrate_password_file: password_path("database.migrate_password_file")?,
            maint_url: url("database.maint_url")?,
            maint_password_file: password_path("database.maint_password_file")?,
            privileged_members,
            tls_mode,
            tls_root_cert,
            tls_allow_unverified,
            write_max_connections,
            read_max_connections,
            min_connections,
            connect_timeout: millis(get, "database.connect_timeout_ms", 5_000)?,
            acquire_timeout: millis(get, "database.acquire_timeout_ms", 3_000)?,
            statement_timeout: millis(get, "database.statement_timeout_ms", 15_000)?,
            lock_timeout: millis(get, "database.lock_timeout_ms", 5_000)?,
            idle_in_transaction_timeout: millis(
                get,
                "database.idle_in_transaction_timeout_ms",
                60_000,
            )?,
            migrate_statement_timeout: millis(
                get,
                "database.migrate_statement_timeout_ms",
                600_000,
            )?,
        },
        api: ApiConfig::new(
            password_path("api.cursor_keys_file")?,
            positive(
                get,
                "api.list_max_concurrent",
                ApiConfig::DEFAULT_LIST_MAX_CONCURRENT,
            )?,
            positive(
                get,
                "api.list_max_concurrent_per_principal",
                ApiConfig::DEFAULT_LIST_MAX_CONCURRENT_PER_PRINCIPAL,
            )?,
            Duration::from_secs(u64::from(positive(
                get,
                "api.cursor_max_age_s",
                ApiConfig::DEFAULT_CURSOR_MAX_AGE_S,
            )?)),
        )?,
        audit: AuditConfig::new(password_path("audit.seal_keys_file")?),
        git_http: git_http(get)?,
        git_ssh: GitSshConfig::load(get)?,
        git_pack: GitPackConfig::load(get)?,
        hosting: HostingConfig::load(get)?,
        review: ReviewConfig::load(get, write_max_connections)?,
        jobs: JobsConfig::load(get)?,
        merge_queue: MergeQueueConfig::load(get)?,
        auto_merge: AutoMergeConfig::load(get)?,
        clients: ClientsConfig::load(get)?,
        feed: FeedConfig::load(get)?,
        maintenance: MaintenanceConfig::load(get)?,
        notify: NotifyConfig::load(get)?,
        web: WebConfig::load(
            get,
            text("web.base_url")?,
            password_path("web.session_key_file")?,
        )?,
        auth: AuthConfig::load(get)?,
        webhook: WebhookConfig::load(get)?,
        mirror: MirrorConfig::load(get)?,
        backup: BackupConfig::load(get)?,
        ci: CiConfig::load(get)?,
        deploy: DeployConfig::load(get)?,
        portal: PortalConfig::load(get)?,
        org: OrgConfig::load(get)?,
        agent: AgentConfig::load(get)?,
        llm: LlmConfig::load(get)?,
    }
    .validate_across()
}

/// `server.trusted_proxies`: unset is none; every entry must parse, and no
/// network may be wider than a /8 (IPv4) or a /32 (IPv6): trusting
/// `0.0.0.0/0` would let every client name its own address
/// (`reason=too_wide`).
fn trusted_proxies(raw: Option<&str>) -> Result<Vec<crate::deploy::IpNet>, ForgeError> {
    const KEY: &str = "server.trusted_proxies";
    let Some(list) = raw.map(str::trim).filter(|l| !l.is_empty()) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for entry in list.split(',') {
        let net = crate::deploy::IpNet::parse(entry.trim()).map_err(|_| invalid(KEY, "invalid"))?;
        let narrowest_allowed = if net.is_ipv4() { 8 } else { 32 };
        if net.prefix() < narrowest_allowed {
            return Err(invalid(KEY, "too_wide"));
        }
        out.push(net);
    }
    Ok(out)
}

/// `server.*` connection limits, defaults from [`ServerLimitsConfig::DEFAULT`].
fn server_limits<'a>(
    get: impl Fn(&str) -> Option<&'a str> + Copy,
) -> Result<ServerLimitsConfig, ForgeError> {
    let d = ServerLimitsConfig::DEFAULT;
    let ms = |t: Duration| u32::try_from(t.as_millis()).unwrap_or(u32::MAX);
    ServerLimitsConfig {
        max_connections: positive(get, "server.max_connections", d.max_connections)?,
        max_connections_per_peer: positive(
            get,
            "server.max_connections_per_peer",
            d.max_connections_per_peer,
        )?,
        header_read_timeout: millis(
            get,
            "server.header_read_timeout_ms",
            ms(d.header_read_timeout),
        )?,
        keep_alive_max: millis(get, "server.keep_alive_max_ms", ms(d.keep_alive_max))?,
        keep_alive_max_requests: positive(
            get,
            "server.keep_alive_max_requests",
            d.keep_alive_max_requests,
        )?,
        write_idle_timeout: millis(
            get,
            "server.write_idle_timeout_ms",
            ms(d.write_idle_timeout),
        )?,
        read_idle_timeout: millis(get, "server.read_idle_timeout_ms", ms(d.read_idle_timeout))?,
        body_read_timeout: millis(get, "server.body_read_timeout_ms", ms(d.body_read_timeout))?,
    }
    .validate()
}

/// `git.http.*`, defaults from [`GitHttpConfig::DEFAULT`].
fn git_http<'a>(get: impl Fn(&str) -> Option<&'a str> + Copy) -> Result<GitHttpConfig, ForgeError> {
    let d = GitHttpConfig::DEFAULT;
    let ms = |t: Duration| u32::try_from(t.as_millis()).unwrap_or(u32::MAX);
    GitHttpConfig {
        fetch_request_max_bytes: positive(
            get,
            "git.http.fetch_request_max_bytes",
            d.fetch_request_max_bytes,
        )?,
        idle_timeout: millis(get, "git.http.idle_timeout_ms", ms(d.idle_timeout))?,
        timeout: millis(get, "git.http.timeout_ms", ms(d.timeout))?,
        body_timeout: millis(get, "git.http.body_timeout_ms", ms(d.body_timeout))?,
        max_object_wants: positive(get, "git.http.max_object_wants", d.max_object_wants)?,
        want_check_timeout: millis(
            get,
            "git.http.want_check_timeout_ms",
            ms(d.want_check_timeout),
        )?,
        max_streams: positive(get, "git.http.max_streams", d.max_streams)?,
        max_streams_per_principal: positive(
            get,
            "git.http.max_streams_per_principal",
            d.max_streams_per_principal,
        )?,
        push_max_bytes: positive(get, "git.http.push_max_bytes", d.push_max_bytes)?,
        push_max_blob_bytes: positive(get, "git.http.push_max_blob_bytes", d.push_max_blob_bytes)?,
        // 0 is allowed: refused at once, as before 2026-11-17.
        busy_wait: Duration::from_millis(u64::from(unsigned(
            get,
            "git.http.busy_wait_ms",
            ms(d.busy_wait),
        )?)),
    }
    .validate()
}

/// `host:port` with a non-empty host and a numeric port (`[::1]:8080` too).
fn valid_bind(bind: &str) -> bool {
    bind.rsplit_once(':')
        .is_some_and(|(host, port)| !host.is_empty() && port.parse::<u16>().is_ok())
}

/// A non-negative integer (`u32`), or `default` when unset.
fn unsigned<'a>(
    get: impl Fn(&str) -> Option<&'a str>,
    key: &'static str,
    default: u32,
) -> Result<u32, ForgeError> {
    match get(key) {
        Some(text) => text.trim().parse().map_err(|_| invalid(key, "invalid")),
        None => Ok(default),
    }
}

fn positive<'a>(
    get: impl Fn(&str) -> Option<&'a str>,
    key: &'static str,
    default: u32,
) -> Result<u32, ForgeError> {
    match unsigned(get, key, default)? {
        0 => Err(invalid(key, "zero")),
        n => Ok(n),
    }
}

fn millis<'a>(
    get: impl Fn(&str) -> Option<&'a str>,
    key: &'static str,
    default: u32,
) -> Result<Duration, ForgeError> {
    positive(get, key, default).map(|ms| Duration::from_millis(u64::from(ms)))
}

#[cfg(test)]
#[path = "config_tests.rs"]
mod tests;
