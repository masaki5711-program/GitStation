#![allow(clippy::expect_used, clippy::panic)] // tests may fail loudly (rust/testing.md)
//! The PFS trial deploy (ops/gitlab-trial) stays consistent with the code:
//! its forge.toml loads with the real loader for serve / worker and for
//! the migrate service (with the environment compose.yml gives each), the
//! plain-HTTP settings are what makes the trial work, and every secret file
//! forge.toml names is mounted by compose.yml and created by
//! setup-server.sh / checked by deploy.sh.

use std::path::{Path, PathBuf};

use forge_core::config::{self, Config, Env};

/// The act-as key file format (`<kid>:<base64 of 32 bytes> active`); synthetic.
const ACT_AS_KEY_LINE: &str = "1:P8GafluNTG+AkaKzxNXm9wgZKjtMXW5/gJGis8TV5vc= active\n";
const KEY_LINE: &str = "1 3f1c9a7e5b2d4c6f8091a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d5e6f7\n";
const SECRETS: &str = "/run/forge/secrets/";

fn read(rel: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(rel);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
        .replace("\r\n", "\n")
}

fn write_secret(path: &Path, text: &str) {
    use std::io::Write as _;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .unwrap_or_else(|e| panic!("create {}: {e}", path.display()));
    file.write_all(text.as_bytes()).expect("write secret");
}

/// The secret file names forge.toml refers to (below /run/forge/secrets/).
fn secret_names(toml: &str) -> Vec<String> {
    toml.lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .filter_map(|l| l.split_once(SECRETS).map(|(_, rest)| rest))
        .map(|rest| rest.trim_end_matches('"').to_owned())
        .collect()
}

/// forge.toml with the container paths moved below a temporary directory
/// and every secret it names created there.
struct Installed {
    _dir: tempfile::TempDir,
    config: PathBuf,
    privileged: PathBuf,
}

impl Installed {
    fn new() -> Self {
        Self::with_secrets(None)
    }

    /// Only the named secrets (what one container mounts), or all of them.
    fn with_secrets(only: Option<&[String]>) -> Self {
        let dir = tempfile::tempdir().expect("temp dir");
        let base = dir.path().to_string_lossy().replace('\\', "/");
        let toml = read("ops/gitlab-trial/forge.toml");
        let secrets = dir.path().join("secrets");
        let privileged = dir.path().join("privileged");
        for d in [&secrets, &privileged, &dir.path().join("repositories")] {
            std::fs::create_dir_all(d).expect("create dir");
        }
        for name in secret_names(&toml) {
            if only.is_some_and(|o| !o.contains(&name)) {
                continue;
            }
            let text = if name.ends_with(".pw") || name == "oidc-client-secret" {
                "synthetic\n"
            } else if name == "act-as-hmac-keys" {
                ACT_AS_KEY_LINE
            } else {
                KEY_LINE
            };
            write_secret(&secrets.join(&name), text);
        }
        write_secret(&privileged.join("db-migrate.pw"), "synthetic\n");
        write_secret(&privileged.join("db-maint.pw"), "synthetic\n");
        let text = toml.replace(SECRETS, &format!("{base}/secrets/")).replace(
            "/var/lib/forge/repositories",
            &format!("{base}/repositories"),
        );
        let config = dir.path().join("forge.toml");
        std::fs::write(&config, text).expect("write config");
        Self {
            _dir: dir,
            config,
            privileged,
        }
    }

    fn load(&self, extra: &[(&str, &str)]) -> Config {
        // What compose.yml passes from .env (synthetic, RFC 5737 addresses).
        let mut pairs = vec![
            ("FORGE_WEB_BASE_URL", "http://192.0.2.10:3306"),
            (
                "FORGE_AUTH_OIDC_ISSUER",
                "http://192.0.2.10:18180/realms/iotpf",
            ),
        ];
        pairs.extend_from_slice(extra);
        config::load(Some(&self.config), &Env::from_pairs(pairs))
            .unwrap_or_else(|e| panic!("ops/gitlab-trial/forge.toml must load: {e:?}"))
    }
}

#[test]
fn the_trial_configuration_loads_for_serve_worker_and_migrate() {
    let installed = Installed::new();
    let serve = installed.load(&[]);
    let base = serve.web.require_base_url().expect("base url");
    assert_eq!(base.origin(), "http://192.0.2.10:3306");
    assert!(base.is_plain_http(), "the trial is plain http");
    let oidc = serve.auth.oidc.as_ref().expect("auth.oidc configured");
    assert!(oidc.allow_insecure_issuer);
    // ADR-0021 amendment 2026-12-02: the directory sync is on since the
    // PFS identity-api endpoint was deployed (2026-12-03), and points at the
    // identity-api container on the portal's network (never the LAN).
    assert!(serve.auth.directory.enabled);
    assert_eq!(
        serve.auth.directory.members_url.as_deref(),
        Some("http://identity-api:8080")
    );
    assert!(serve.web.session_keys().expect("session keys").is_some());
    // Acting for a person (the Kanflow integration): without the key every
    // Forge-Act-As call is FG-AUTH-0003 act_as_not_configured.
    let act_as = serve
        .auth
        .act_as_keys()
        .expect("act-as keys parse")
        .expect("auth.act_as_hmac_keys_file configured");
    assert_eq!(act_as.active_kid().expect("one active key"), 1);
    serve
        .database
        .reject_privileged_logins()
        .expect("serve / worker never see the migration login (ADR-0018)");

    let migrate_pw = installed.privileged.join("db-migrate.pw");
    let migrate_pw = migrate_pw.to_string_lossy();
    let migrate = installed.load(&[
        (
            "FORGE_DATABASE_MIGRATE_URL",
            "postgres://forge_migrator@db:5432/forge",
        ),
        ("FORGE_DATABASE_MIGRATE_PASSWORD_FILE", migrate_pw.as_ref()),
    ]);
    assert!(migrate
        .database
        .migrate_password()
        .expect("readable")
        .is_some());
}

/// The secret files the one-shot `maint` service mounts (one bind mount
/// per file below /run/forge/secrets, never the whole directory).
fn maint_secret_mounts(compose: &str) -> Vec<String> {
    let start = compose.find("\n  maint:\n").expect("the maint service");
    let rest = &compose[start + 1..];
    let end = rest[2..].find("\n  serve:\n").map_or(rest.len(), |i| i + 2);
    let block = &rest[..end];
    assert!(
        !block.contains("./secrets:/run/forge/secrets"),
        "maint mounts single files, not the secrets directory"
    );
    assert!(
        !block.contains("data/repositories"),
        "maint does not need the repositories"
    );
    block
        .lines()
        .filter_map(|l| l.trim().strip_prefix("- ./secrets/"))
        .map(|l| {
            let (name, target) = l.split_once(':').expect("a bind mount");
            assert_eq!(
                target,
                format!("{SECRETS}{name}:ro"),
                "same path in the container, read-only"
            );
            name.to_owned()
        })
        .collect()
}

/// The maint service sees only what `forge admin agent-key register`
/// needs: its configuration loads from those files alone, reads the key
/// file, the app login (to read the key table) and the maintenance login.
#[test]
fn the_maint_service_mounts_only_what_agent_key_register_needs() {
    let compose = read("ops/gitlab-trial/compose.yml");
    let mounts = maint_secret_mounts(&compose);
    assert!(
        mounts.iter().any(|m| m == "agent-signing-keys"),
        "{mounts:?}"
    );
    let installed = Installed::with_secrets(Some(&mounts));
    let maint_pw = installed.privileged.join("db-maint.pw");
    let maint_pw = maint_pw.to_string_lossy();
    let maint = installed.load(&[
        (
            "FORGE_DATABASE_MAINT_URL",
            "postgres://forge_maint@db:5432/forge",
        ),
        ("FORGE_DATABASE_MAINT_PASSWORD_FILE", maint_pw.as_ref()),
    ]);
    assert!(maint.database.maint_url().is_ok());
    assert!(maint.database.maint_password().expect("readable").is_some());
    assert_eq!(
        maint
            .agent
            .signing_keys()
            .expect("key file readable")
            .expect("configured")
            .signing_kid(),
        1
    );
    assert!(
        maint.database.reject_privileged_logins().is_err(),
        "serve / worker would refuse the maint configuration (ADR-0018)"
    );
    assert!(compose.contains("FORGE_DATABASE_MAINT_URL: postgres://forge_maint@db:5432/forge"));
    assert!(
        compose.contains("./secrets-privileged/db-maint.pw:/run/forge/privileged/db-maint.pw:ro")
    );
}

/// Plan 16 A5: the trial can publish agent parts — the signing key file is
/// configured and read (kid 1 signs), the parts project is the default, and
/// the MCP allow-list names the production Kanflow host.
#[test]
fn the_trial_can_sign_agent_parts() {
    let installed = Installed::new(); // the key file lives as long as this
    let agent = installed.load(&[]).agent;
    assert!(agent
        .signing_keys_file
        .as_deref()
        .is_some_and(|p| p.ends_with("secrets/agent-signing-keys")));
    let keys = agent
        .signing_keys()
        .expect("agent signing keys parse")
        .expect("agent.signing_keys_file configured");
    assert_eq!(keys.signing_kid(), 1, "setup-server.sh writes kid 1");
    assert_eq!(agent.parts_repository, "marketplace/parts");
    assert_eq!(agent.mcp_allowed_hosts, ["pp-21.ymma.emi.yamaha.co.jp"]);
    assert!(
        agent.hook_test_image.is_some(),
        "A5b needs the hook test image"
    );
}

fn mcp_part(json: &str, caps: &str) -> forge_agent::Part {
    use forge_agent::{parse_part, TreeEntry, MANIFEST};
    let manifest = format!(
        "slug = \"mcp-x\"\nkind = \"mcp\"\nversion = \"1.0.0\"\ncapabilities = [{caps}]\nfiles = ['.mcp.json']\n"
    );
    parse_part(&[
        TreeEntry::file(MANIFEST, manifest),
        TreeEntry::file(".mcp.json", json),
    ])
    .unwrap_or_else(|p| panic!("part parses: {p:?}"))
}

/// The MCP parts against the trial's allow-list with the publish scan: the
/// literal Kanflow URL passes, the `${KANFLOW_URL:-…}` form does not parse
/// as a URL and is refused, and mcp-gitstation (stdio) names no host.
#[test]
fn the_trial_mcp_allow_list_passes_the_recommended_part_urls() {
    let policy = forge_agent::ScanPolicy {
        mcp_allowed_hosts: Installed::new().load(&[]).agent.mcp_allowed_hosts,
    };
    let kanflow = r#"{"mcpServers":{"kanflow":{"type":"http","url":"http://pp-21.ymma.emi.yamaha.co.jp:3000/api/mcp","headers":{"Authorization":"Bearer ${KANFLOW_TOKEN:-not-configured}"}}}}"#;
    let got = forge_agent::scan(&mcp_part(kanflow, "\"network\""), &policy);
    assert!(got.is_empty(), "{got:?}");
    let placeholder = r#"{"mcpServers":{"kanflow":{"type":"http","url":"${KANFLOW_URL:-https://kanflow-url-not-configured.invalid}/api/mcp"}}}"#;
    let got = forge_agent::scan(&mcp_part(placeholder, "\"network\""), &policy);
    assert!(
        got.iter().any(|p| p.reason == "mcp_host_not_allowed"),
        "{got:?}"
    );
    let gitstation = r#"{"mcpServers":{"gitstation":{"type":"stdio","command":"gstn","args":["mcp"],"env":{"GSTN_TOKEN":"${GSTN_AGENT_TOKEN:-}"}}}}"#;
    let got = forge_agent::scan(&mcp_part(gitstation, "\"exec\""), &policy);
    assert!(got.is_empty(), "{got:?}");
}

/// deploy.sh registers the agent signing key idempotently (only a kid
/// without a row) through the one-shot maint service, after the new
/// version is live, and setup-server.sh creates the key like the others.
#[test]
fn deploy_registers_the_agent_signing_key_once() {
    let deploy = code_lines(&read("ops/gitlab-trial/deploy.sh"));
    let setup = read("ops/gitlab-trial/setup-server.sh");
    let compose = read("ops/gitlab-trial/compose.yml");
    assert!(setup.contains(
        "for name in cursor-keys audit-seal-keys web-session-keys ci-secret-keys webhook-secret-keys agent-signing-keys; do"
    ));
    // forge itself decides "already registered" (and refuses another key):
    // no count in the shell, and a failure fails the deploy.
    assert!(!deploy.contains("forge.agent_signing_keys WHERE"));
    let register = deploy
        .find(
            "--profile ops run --rm maint admin agent-key register --kid \"$kid\" \\\n    || die ",
        )
        .expect("the registration, fatal");
    let migrate = deploy
        .find("--profile ops run --rm migrate")
        .expect("the migrate");
    let cutover = deploy
        .find("up -d --wait --wait-timeout 240 serve worker")
        .expect("the cutover");
    let trap = deploy.find("trap on_failure EXIT").expect("the trap");
    assert!(
        trap < migrate && migrate < register && register < cutover,
        "registered after migrate, before the new version is live, under on_failure"
    );
    assert!(compose.contains("maint:"));
    // A count the database did not answer is `unknown`, never 0, and the
    // failure handler restarts nothing on it.
    assert!(deploy.contains("|| return 1"));
    let unknown = deploy
        .find("elif [ \"$after\" = unknown ]; then")
        .expect("unknown handled");
    let changed = deploy
        .find("elif [ \"$after\" != \"$APPLIED_BEFORE\" ]; then")
        .expect("schema changed");
    assert!(unknown < changed);
}

#[test]
fn the_trial_llm_shares_kanflows_ollama_without_reloading_the_model() {
    // The Ollama is shared with Kanflow: the same model, num_ctx and
    // keep_alive as Kanflow sends, or Ollama reloads the model for each.
    let llm = Installed::new().load(&[]).llm;
    assert!(llm.enabled);
    assert_eq!(llm.num_ctx, 12_288);
    assert_eq!(llm.keep_alive.as_deref(), Some("168h"));
    let model = llm.model.expect("llm.model pinned");
    // Since 2026-12-18 the model Kanflow loads as `qwen4:latest` (same
    // digest; the idle gate matches the resident model by digest).
    assert_eq!(model.name, "qwen4:35b-a3b-q4_K_M");
    assert_eq!(
        model.digest,
        "2590105c1e3ff8b0af8a47323af2ad954b1d4d547ff93b56ec765f9967d397cd"
    );
    assert_eq!(llm.timeout, std::time::Duration::from_millis(300_000));
    assert_eq!(llm.concurrency, 1);
    // The translation (ADR-0043 Amendment 2026-12-17) reuses that model and
    // context and calls it in short slices so the other apps interleave.
    let t = &llm.translate;
    assert!(t.enabled);
    assert!(t.daytime_without_gate);
    assert_eq!((t.chunk_chars, t.num_predict), (400, 600));
    assert_eq!(t.timeout, std::time::Duration::from_millis(20_000));
    assert_eq!((t.duty_day_percent, t.duty_night_percent), (15, 50));
    assert_eq!(t.quiet_after, std::time::Duration::from_secs(30));
}

#[test]
fn every_secret_is_mounted_created_and_checked() {
    let toml = read("ops/gitlab-trial/forge.toml");
    let compose = read("ops/gitlab-trial/compose.yml");
    let setup = read("ops/gitlab-trial/setup-server.sh");
    let deploy = read("ops/gitlab-trial/deploy.sh");
    let names = secret_names(&toml);
    assert!(names.len() >= 7, "{names:?}");
    assert!(compose.contains("./secrets:/run/forge/secrets:ro"));
    for name in &names {
        assert!(
            deploy.contains(&format!("secrets/{name}")),
            "deploy.sh checks {name}"
        );
        assert!(
            name == "oidc-client-secret" || setup.contains(name.as_str()),
            "setup-server.sh creates {name}"
        );
    }
    // The privileged files: created by setup, checked by deploy, mounted
    // into their one container only.
    for name in ["db-migrate.pw", "db-maint.pw", "pg-superuser.pw"] {
        assert!(setup.contains(name), "setup-server.sh creates {name}");
        assert!(
            deploy.contains(&format!("secrets-privileged/{name}")),
            "deploy.sh checks {name}"
        );
    }
    assert_eq!(
        compose.matches("./secrets-privileged/").count(),
        3,
        "only db, migrate and maint mount a privileged file"
    );
    // Never a destructive compose command in the deploy (comments may say so).
    let code: String = deploy
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n");
    for bad in ["down", "volume rm", "prune", "dropdb", "DROP DATABASE"] {
        assert!(!code.contains(bad), "deploy.sh must not run `{bad}`");
    }
    // Pipeline variables never redirect the deploy, and every exit after
    // the stop goes through the failure handler.
    for env in ["GS_DEPLOY_DIR", "GS_KEEP_BACKUPS"] {
        assert!(!code.contains(env), "deploy.sh must not read {env}");
    }
    assert!(code.contains("trap on_failure EXIT"));
    let stop = code.find("stop serve worker").expect("the stop");
    let trap = code.find("trap on_failure EXIT").expect("the trap");
    let shipped = code.find("SHIPPED=").expect("the bootstrap version");
    assert!(
        trap < stop && shipped < stop,
        "preconditions and the trap come before the stop"
    );
    // Every service runs without new privileges and with dropped capabilities.
    assert_eq!(
        compose.matches("cap_drop: [ALL]").count(),
        2,
        "db and x-forge"
    );
    assert_eq!(
        compose.matches("no-new-privileges:true").count(),
        2,
        "db and x-forge"
    );
}

/// The runner's bash runs with `-o pipefail`: on the first build only this
/// commit's image exists, so `grep -v` of it matches nothing and exits 1,
/// which failed `build:image` after a good build (pipeline 6766).
#[test]
fn image_cleanup_tolerates_an_empty_filter_under_pipefail() {
    let ci = read(".gitlab-ci.yml");
    let line = ci
        .lines()
        .find(|l| l.contains("grep -vF \":$CI_COMMIT_SHORT_SHA\""))
        .expect("cleanup filter line");
    assert!(
        line.contains("{ grep -vF \":$CI_COMMIT_SHORT_SHA\" || true; }"),
        "the cleanup filter must not fail the job when nothing matches: {line}"
    );
}

/// Lines that are not comments (`#`), for "never runs X" checks.
fn code_lines(text: &str) -> String {
    text.lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n")
}

/// GitStation's own CI/CD on the trial server (README 「自前の CI/CD」):
/// the worker has an ssh client and a deploy key, the allowed networks
/// come from the optional .env value, and the key is generated by
/// setup-server.sh, which prints only its public half.
#[test]
fn the_worker_is_configured_to_deploy_over_ssh() {
    let installed = Installed::new();
    let serve = installed.load(&[]);
    let key = serve
        .deploy
        .ssh_key_file
        .as_ref()
        .expect("deploy.ssh_key_file is set");
    assert!(key.ends_with("secrets/deploy-ssh-key"), "{}", key.display());
    assert!(serve.deploy.allowed_networks.is_empty());
    // compose.yml passes an unset DEPLOY_ALLOWED_NETWORKS as "".
    let unset = installed.load(&[("FORGE_DEPLOY_ALLOWED_NETWORKS", "")]);
    assert!(unset.deploy.allowed_networks.is_empty());
    let one = installed.load(&[("FORGE_DEPLOY_ALLOWED_NETWORKS", "192.0.2.10/32")]);
    assert_eq!(one.deploy.allowed_networks.len(), 1);

    let compose = read("ops/gitlab-trial/compose.yml");
    assert!(compose.contains("FORGE_DEPLOY_ALLOWED_NETWORKS: ${DEPLOY_ALLOWED_NETWORKS:-}"));
    let dockerfile = read("ops/gitlab-trial/Dockerfile");
    // The runtime stage's install (the gstn build stage installs mingw-w64).
    let runtime = dockerfile
        .split_once(" AS runtime")
        .expect("the runtime stage")
        .1;
    let install = runtime
        .lines()
        .find(|l| l.contains("apt-get install"))
        .expect("the runtime apt-get install");
    assert!(install.contains(" openssh-client "), "{install}");

    let setup = read("ops/gitlab-trial/setup-server.sh");
    let code = code_lines(&setup);
    assert!(code.contains("ssh-keygen -q -t ed25519 -N ''"));
    assert!(code.contains("chmod 600 \"$keydir/key\""));
    assert!(code.contains("chown \"$GS_USER:$GS_USER\" \"$keydir/key\""));
    assert!(
        code.contains("mv -n \"$keydir/key\" \"$DEPLOY_KEY\""),
        "never overwritten"
    );
    assert!(
        code.contains("ssh-keygen -y -f \"$DEPLOY_KEY\""),
        "prints the public half"
    );
    for leak in [
        "cat \"$DEPLOY_KEY\"",
        "cat \"$keydir/key\"",
        "echo \"$DEPLOY_KEY",
    ] {
        assert!(
            !code.contains(leak),
            "setup-server.sh must not print the private key: {leak}"
        );
    }
}

/// The opt-in runner keeps ops/runner's model (rootless Podman inside, no
/// Docker socket, not privileged, no published port) and stays inside its
/// own names and limits on the shared server.
#[test]
fn the_trial_runner_is_bounded_and_isolated() {
    let compose = read("ops/gitlab-trial/compose.runner.yml");
    let code = code_lines(&compose);
    assert!(code.contains("name: gitstation-trial-runner\n"));
    assert!(code.contains("user: podman"));
    for bad in [
        "docker.sock",
        "ports:",
        "privileged",
        "network_mode",
        "pid:",
        "/var/run",
        "./secrets:",
        "secrets-privileged",
    ] {
        assert!(
            !code.contains(bad),
            "compose.runner.yml must not have {bad}"
        );
    }
    for limit in ["mem_limit: ", "cpus: ", "pids_limit: "] {
        assert!(code.contains(limit), "compose.runner.yml sets {limit}");
    }
    for line in code.lines().map(str::trim) {
        for prefix in ["container_name: ", "name: "] {
            if let Some(name) = line.strip_prefix(prefix) {
                assert!(name.starts_with("gitstation-trial-runner"), "{line}");
            }
        }
    }
    assert!(code.contains("./secrets-runner/token:/etc/forge-runner/token:ro"));
    // Every capability dropped but the two newuidmap / newgidmap need.
    assert!(code.contains("cap_drop: [ALL]"));
    assert!(code.contains("cap_add: [SETUID, SETGID]\n"));
    // The runner is not part of the GitStation deploy.
    assert!(!read("ops/gitlab-trial/compose.yml").contains("forge-runner"));
    let runner = code_lines(&read("ops/gitlab-trial/runner.sh"));
    for bad in [
        "prune",
        " down",
        "rm -rf",
        "docker rm",
        "volume rm",
        "GS_DEPLOY_DIR",
    ] {
        assert!(!runner.contains(bad), "runner.sh must not run `{bad}`");
    }
    assert!(runner.contains("-p \"$PROJECT\""));
    assert!(runner.contains("PROJECT=gitstation-trial-runner"));
    assert!(read("ops/runner/Dockerfile").contains("ARG RUNNER_BUILD_JOBS="));
    // Job images: the official Docker Hub images only, checked before every
    // start (forge-runner itself refuses an image without a digest).
    assert!(runner.contains("\nimage_registries = [\"docker.io/library/\"]\n"));
    assert!(runner.contains(r#"grep -qx 'image_registries = \["docker.io/library/"\]' "$CONFIG""#));
    let preflight = runner.find("preflight() {").expect("preflight");
    assert!(runner[preflight..].starts_with("preflight() {\n  grep -qx 'image_registries"));
    // The runner's only tag is the demo's: GitStation's own jobs never land here.
    let readme = read("ops/gitlab-trial/README.md");
    assert!(readme.contains("forge admin runner register --name trial-1 --tags trial-demo "));
    let ci = read("ops/gitlab-trial/deploy-target/hello-app.forge-ci.yml");
    let tags: Vec<_> = ci.lines().filter(|l| l.contains("tags:")).collect();
    assert!(
        !tags.is_empty() && tags.iter().all(|l| l.trim() == "tags: [trial-demo]"),
        "{tags:?}"
    );
    for image in ci.lines().filter_map(|l| l.trim().strip_prefix("image: ")) {
        let (name, digest) = image.split_once("@sha256:").expect("pinned by digest");
        assert!(name.starts_with("docker.io/library/"), "{image}");
        assert!(
            digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()),
            "{image}"
        );
    }
    assert!(!code_lines(&read(".forge-ci.yml")).contains("trial-demo"));
}

/// deploy.sh requires the deploy key only while forge.toml enables
/// [deploy] with it, and names setup-server.sh when it stops.
#[test]
fn deploy_requires_the_key_only_when_deploy_is_enabled() {
    let deploy = code_lines(&read("ops/gitlab-trial/deploy.sh"));
    assert!(deploy.contains(
        "if grep -Eq '^ssh_key_file = \"/run/forge/secrets/deploy-ssh-key\"' \"$SRC/ops/gitlab-trial/forge.toml\"; then"
    ));
    assert!(read("ops/gitlab-trial/forge.toml")
        .contains("\nssh_key_file = \"/run/forge/secrets/deploy-ssh-key\"\n"));
    for line in deploy.lines().filter(|l| l.contains("die \"secret ")) {
        assert!(line.contains("setup-server.sh"), "{line}");
    }
}

/// The deploy target kit: the dispatcher's allow-list and strict match, the
/// forced command in authorized_keys, the lock shared by deploy and
/// rollback, the fixed build recipe, and no real address in any file.
#[test]
fn the_deploy_target_kit_is_restricted() {
    let kit = "ops/gitlab-trial/deploy-target/";
    let dispatch = code_lines(&read(&format!("{kit}dispatch")));
    assert!(dispatch
        .contains("re='^([a-z0-9][a-z0-9._-]{0,63}) (deploy|health|rollback) ([0-9a-f]{40})$'"));
    assert!(dispatch.contains("[[ \"$cmd\" =~ $re ]]"));
    assert!(dispatch.contains("exec \"$path\" \"$verb\" \"$sha\""));
    for bad in ["eval", "bash -c", "sh -c", "set -- $"] {
        assert!(!dispatch.contains(bad), "dispatch must not use `{bad}`");
    }
    // One allow-listed script, mapped to one fixed path.
    assert_eq!(dispatch.matches(") path=").count(), 1);
    assert!(dispatch.contains("hello-app) path=\"$BASE/scripts/hello-app\""));

    let setup = code_lines(&read(&format!("{kit}setup-target.sh")));
    assert!(setup.contains("'restrict,from=\"%s\",command=\"%s/dispatch\" %s\\n' \"$FROM\""));
    assert!(setup.contains("valid_from \"$FROM\" || die \"--from is required"));
    assert!(setup.contains("BASE=/opt/forge-deploy"));
    assert!(setup.contains("install -o root -g root -m 0755 \"$KIT/dispatch\""));
    assert!(setup.contains("ssh-keygen -l -f \"$HOST_KEY\""));
    // Rootless Podman: never the docker group (removed when present), the
    // packages are checked and never installed, subordinate ids and linger.
    assert!(setup.contains("gpasswd -d \"$USER_NAME\" docker"));
    assert!(setup.contains("  apt-get install podman uidmap\\n"));
    assert!(setup.contains("usermod --add-subuids"));
    assert!(setup.contains("loginctl enable-linger \"$USER_NAME\""));
    for bad in [
        "sshd_config",
        "prune",
        "systemctl",
        "usermod -aG",
        "apt-get install -",
        "apt install",
    ] {
        assert!(
            !setup.contains(bad),
            "setup-target.sh must not touch `{bad}`"
        );
    }

    let app = code_lines(&read(&format!("{kit}hello-app")));
    let lock = app.find("flock -w").expect("the lock");
    let both = app
        .find("deploy|rollback)")
        .expect("deploy and rollback share a branch");
    assert!(both < lock, "deploy and rollback take the same lock");
    assert!(
        app.contains("-f \"$KIT/Containerfile\""),
        "the kit's Containerfile, never the commit's"
    );
    assert!(
        app.contains("archive \"$sha\" public | tar -x --no-same-owner"),
        "only public/ of the commit, owned by gs-deploy"
    );
    assert!(
        app.contains("find \"$tmp\" -type l"),
        "symbolic links refused"
    );
    assert!(app.contains("rm -f \"$tmp/public/version\""));
    assert!(app.contains("readonly NAME=gs-demo-hello-web"));
    assert!(app.contains("export LC_ALL=C"));
    assert!(dispatch.contains("export LC_ALL=C"));
    // rollback checks the ancestor of main too (release() for both verbs).
    let release = app.find("release() {").expect("release");
    assert!(app[release..].contains("on_ref || fail \"commit is not on $DEPLOY_REF\""));
    assert!(app.contains("cleanup || log"));
    for bad in ["docker", " prune", "system reset", "source ", ". \"$CONF\""] {
        assert!(!app.contains(bad), "hello-app must not run `{bad}`");
    }
    // The time budget fits forge's defaults (script 900 s, health 120 s).
    let num = |key: &str| -> u64 {
        app.split_whitespace()
            .find_map(|w| w.strip_prefix(&format!("{key}=")))
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(|| panic!("{key} in hello-app"))
    };
    let worst =
        num("LOCK_WAIT") + num("FETCH_TIMEOUT") + num("BUILD_TIMEOUT") + 2 * num("RUN_TIMEOUT");
    assert!(worst < 900, "deploy / rollback worst case {worst} s");
    assert!(num("HEALTH_DEADLINE") + 10 < 120, "health deadline");
    let image = read(&format!("{kit}hello-app.Containerfile"));
    assert!(image.contains("@sha256:"), "the demo base image is pinned");

    // The demo's CI is the test-environment one with only the image and
    // the runner tags changed.
    let normalize = |s: &str| {
        code_lines(s)
            .lines()
            .filter(|l| !l.contains("image:") && !l.contains("tags:"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert_eq!(
        normalize(&read(&format!("{kit}hello-app.forge-ci.yml"))),
        normalize(&read("ops/test-env/m4-hello-app/.forge-ci.yml"))
    );

    // No real address in the new files: only 192.0.2.x (RFC 5737) and loopback.
    for file in [
        "ops/gitlab-trial/README.md",
        "ops/gitlab-trial/compose.runner.yml",
        "ops/gitlab-trial/runner.sh",
        "ops/runbooks/gitlab-trial-deploy.md",
        "ops/gitlab-trial/deploy-target/dispatch",
        "ops/gitlab-trial/deploy-target/hello-app",
        "ops/gitlab-trial/deploy-target/setup-target.sh",
        "ops/gitlab-trial/deploy-target/hello-app.Containerfile",
    ] {
        for addr in ipv4_literals(&read(file)) {
            assert!(
                addr.starts_with("192.0.2.") || addr == "127.0.0.1" || addr == "0.0.0.0",
                "{file}: {addr} is not a documentation address"
            );
        }
    }
}

/// Dotted quads in `text`.
fn ipv4_literals(text: &str) -> Vec<String> {
    text.split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .map(|w| w.trim_matches('.'))
        .filter(|w| {
            let parts: Vec<_> = w.split('.').collect();
            parts.len() == 4
                && parts
                    .iter()
                    .all(|p| !p.is_empty() && p.parse::<u8>().is_ok())
        })
        .map(str::to_owned)
        .collect()
}

/// The dispatcher's argument validation, executed (Unix: bash is there).
#[cfg(unix)]
#[test]
fn the_dispatcher_accepts_only_script_verb_sha() {
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../ops/gitlab-trial/deploy-target/test-dispatch.sh");
    let out = std::process::Command::new("bash")
        .arg(&script)
        .output()
        .expect("run bash");
    assert!(
        out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The image ships the gstn binaries and their manifest at forge's default
/// `clients.dir` (`/usr/local/bin/forge` → `/usr/local/share/forge/clients`):
/// both targets built in the image, the manifest written beside them.
#[test]
fn the_image_ships_gstn_at_the_default_clients_dir() {
    let dockerfile = read("ops/gitlab-trial/Dockerfile");
    let code = code_lines(&dockerfile);
    assert!(code.contains("FROM forge AS gstn"));
    assert!(code.contains("cargo build --release --locked -p forge-client --bin gstn \\"));
    assert!(code.contains("--target x86_64-pc-windows-gnu"));
    assert!(code.contains("gcc-mingw-w64-x86-64"));
    for file in [
        "gstn-linux-x86_64",
        "gstn-windows-x86_64.exe",
        "manifest.json",
    ] {
        assert!(code.contains(&format!("/out/clients/{file}")), "{file}");
    }
    assert!(code.contains("COPY --from=forge /out/forge /usr/local/bin/forge"));
    assert!(code.contains("COPY --from=gstn /out/clients /usr/local/share/forge/clients"));
    // forge.toml leaves clients.dir to the default.
    assert!(!read("ops/gitlab-trial/forge.toml").contains("[clients]"));
    // Its own cargo cache (not forge's), and a manifest entry is checked
    // before it is written.
    assert!(code.contains("id=gitstation-trial-gstn-target,target=/src/target"));
    assert!(code.contains("grep -Eqx '[0-9a-f]{64}'"));
    // The pipeline validates the shipped files against the manifest.
    let ci = code_lines(&read(".gitlab-ci.yml"));
    assert!(ci.contains("-s < ops/gitlab-trial/check-clients.sh"));
    let check = read("ops/gitlab-trial/check-clients.sh");
    for file in [
        "gstn-linux-x86_64",
        "gstn-windows-x86_64.exe",
        "manifest.json",
    ] {
        assert!(check.contains(file), "{file}");
    }
}

/// Only the worker joins the PFS portal's Docker network (external), so
/// the directory sync reaches `identity-api` by name on this host; serve
/// and the database stay on the project's own network.
#[test]
fn only_the_worker_joins_the_portal_network() {
    let compose = code_lines(&read("ops/gitlab-trial/compose.yml"));
    assert!(
        compose.contains("networks: [gitstation, iotpf-portal]"),
        "the worker joins both networks"
    );
    assert_eq!(
        compose.matches("iotpf-portal]").count(),
        1,
        "only one service joins the portal network"
    );
    let defs = compose
        .split("\nnetworks:")
        .nth(1)
        .expect("top-level networks");
    assert!(defs.contains("name: iotpf-portal_ui-net"), "{defs}");
    assert!(defs.contains("external: true"), "{defs}");
}
