//! Every configuration key, its environment variable and value type.

/// The value type of a key: a TOML integer is accepted only for `Number`,
/// a TOML boolean only for `Bool` (environment values are always text).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Text,
    Number,
    Bool,
}

/// A configuration key, its environment variable, and its value type.
#[derive(Debug, Clone, Copy)]
pub struct Key {
    pub key: &'static str,
    pub env: &'static str,
    pub kind: Kind,
}

const fn text(key: &'static str, env: &'static str) -> Key {
    Key {
        key,
        env,
        kind: Kind::Text,
    }
}

const fn number(key: &'static str, env: &'static str) -> Key {
    Key {
        key,
        env,
        kind: Kind::Number,
    }
}

const fn boolean(key: &'static str, env: &'static str) -> Key {
    Key {
        key,
        env,
        kind: Kind::Bool,
    }
}

/// Every configuration key. `env` equals `env_name(key)` (tested).
pub const KEYS: &[Key] = &[
    text("server.bind", "FORGE_SERVER_BIND"),
    // Plan 24 P2 review: the reverse proxies whose X-Forwarded-For is believed.
    text("server.trusted_proxies", "FORGE_SERVER_TRUSTED_PROXIES"),
    // M1 phase 9 MR0: connection fairness.
    number("server.max_connections", "FORGE_SERVER_MAX_CONNECTIONS"),
    number(
        "server.max_connections_per_peer",
        "FORGE_SERVER_MAX_CONNECTIONS_PER_PEER",
    ),
    number(
        "server.header_read_timeout_ms",
        "FORGE_SERVER_HEADER_READ_TIMEOUT_MS",
    ),
    number("server.keep_alive_max_ms", "FORGE_SERVER_KEEP_ALIVE_MAX_MS"),
    number(
        "server.keep_alive_max_requests",
        "FORGE_SERVER_KEEP_ALIVE_MAX_REQUESTS",
    ),
    number(
        "server.write_idle_timeout_ms",
        "FORGE_SERVER_WRITE_IDLE_TIMEOUT_MS",
    ),
    number(
        "server.read_idle_timeout_ms",
        "FORGE_SERVER_READ_IDLE_TIMEOUT_MS",
    ),
    number(
        "server.body_read_timeout_ms",
        "FORGE_SERVER_BODY_READ_TIMEOUT_MS",
    ),
    text("storage.root", "FORGE_STORAGE_ROOT"),
    text("database.url", "FORGE_DATABASE_URL"),
    text("database.password_file", "FORGE_DATABASE_PASSWORD_FILE"),
    text("database.migrate_url", "FORGE_DATABASE_MIGRATE_URL"),
    text(
        "database.migrate_password_file",
        "FORGE_DATABASE_MIGRATE_PASSWORD_FILE",
    ),
    text("database.maint_url", "FORGE_DATABASE_MAINT_URL"),
    text(
        "database.maint_password_file",
        "FORGE_DATABASE_MAINT_PASSWORD_FILE",
    ),
    text(
        "database.privileged_members",
        "FORGE_DATABASE_PRIVILEGED_MEMBERS",
    ),
    text("database.tls_mode", "FORGE_DATABASE_TLS_MODE"),
    text("database.tls_root_cert", "FORGE_DATABASE_TLS_ROOT_CERT"),
    boolean(
        "database.tls_allow_unverified",
        "FORGE_DATABASE_TLS_ALLOW_UNVERIFIED",
    ),
    number(
        "database.write_max_connections",
        "FORGE_DATABASE_WRITE_MAX_CONNECTIONS",
    ),
    number(
        "database.read_max_connections",
        "FORGE_DATABASE_READ_MAX_CONNECTIONS",
    ),
    number("database.min_connections", "FORGE_DATABASE_MIN_CONNECTIONS"),
    number(
        "database.connect_timeout_ms",
        "FORGE_DATABASE_CONNECT_TIMEOUT_MS",
    ),
    number(
        "database.acquire_timeout_ms",
        "FORGE_DATABASE_ACQUIRE_TIMEOUT_MS",
    ),
    number(
        "database.statement_timeout_ms",
        "FORGE_DATABASE_STATEMENT_TIMEOUT_MS",
    ),
    number("database.lock_timeout_ms", "FORGE_DATABASE_LOCK_TIMEOUT_MS"),
    number(
        "database.idle_in_transaction_timeout_ms",
        "FORGE_DATABASE_IDLE_IN_TRANSACTION_TIMEOUT_MS",
    ),
    number(
        "database.migrate_statement_timeout_ms",
        "FORGE_DATABASE_MIGRATE_STATEMENT_TIMEOUT_MS",
    ),
    // M1 phase 8b MR6: the AES-256-GCM keys of the opaque list cursors.
    text("api.cursor_keys_file", "FORGE_API_CURSOR_KEYS_FILE"),
    number("api.list_max_concurrent", "FORGE_API_LIST_MAX_CONCURRENT"),
    number(
        "api.list_max_concurrent_per_principal",
        "FORGE_API_LIST_MAX_CONCURRENT_PER_PRINCIPAL",
    ),
    number("api.cursor_max_age_s", "FORGE_API_CURSOR_MAX_AGE_S"),
    // C8: the HMAC keys of the audit seal (ADR-0018 §4).
    text("audit.seal_keys_file", "FORGE_AUDIT_SEAL_KEYS_FILE"),
    // M1 phase 9 MR3: Smart HTTP limits (ADR-0007 amendment).
    number(
        "git.http.fetch_request_max_bytes",
        "FORGE_GIT_HTTP_FETCH_REQUEST_MAX_BYTES",
    ),
    number("git.http.idle_timeout_ms", "FORGE_GIT_HTTP_IDLE_TIMEOUT_MS"),
    number("git.http.timeout_ms", "FORGE_GIT_HTTP_TIMEOUT_MS"),
    number("git.http.body_timeout_ms", "FORGE_GIT_HTTP_BODY_TIMEOUT_MS"),
    number(
        "git.http.max_object_wants",
        "FORGE_GIT_HTTP_MAX_OBJECT_WANTS",
    ),
    number(
        "git.http.want_check_timeout_ms",
        "FORGE_GIT_HTTP_WANT_CHECK_TIMEOUT_MS",
    ),
    number("git.http.max_streams", "FORGE_GIT_HTTP_MAX_STREAMS"),
    // M1 phase 9 MR4: the push size limit (receive.maxInputSize).
    number("git.http.push_max_bytes", "FORGE_GIT_HTTP_PUSH_MAX_BYTES"),
    // M3 X8: the largest blob a push may bring (pre-receive push checks).
    number(
        "git.http.push_max_blob_bytes",
        "FORGE_GIT_HTTP_PUSH_MAX_BLOB_BYTES",
    ),
    number(
        "git.http.max_streams_per_principal",
        "FORGE_GIT_HTTP_MAX_STREAMS_PER_PRINCIPAL",
    ),
    // Load test 2026-11-17 F1 / F4: the bounded wait over a git cap.
    number("git.http.busy_wait_ms", "FORGE_GIT_HTTP_BUSY_WAIT_MS"),
    // M4 C13: the SSH git transport (ADR-0033).
    boolean("git.ssh.enabled", "FORGE_GIT_SSH_ENABLED"),
    text("git.ssh.bind", "FORGE_GIT_SSH_BIND"),
    text("git.ssh.host_key_file", "FORGE_GIT_SSH_HOST_KEY_FILE"),
    text("git.ssh.clone_host", "FORGE_GIT_SSH_CLONE_HOST"),
    number("git.ssh.max_connections", "FORGE_GIT_SSH_MAX_CONNECTIONS"),
    number(
        "git.ssh.max_connections_per_peer",
        "FORGE_GIT_SSH_MAX_CONNECTIONS_PER_PEER",
    ),
    number(
        "git.ssh.connections_per_minute_per_peer",
        "FORGE_GIT_SSH_CONNECTIONS_PER_MINUTE_PER_PEER",
    ),
    number(
        "git.ssh.auth_failures_per_minute_per_peer",
        "FORGE_GIT_SSH_AUTH_FAILURES_PER_MINUTE_PER_PEER",
    ),
    number("git.ssh.auth_timeout_ms", "FORGE_GIT_SSH_AUTH_TIMEOUT_MS"),
    number(
        "git.ssh.max_unauthenticated_connections",
        "FORGE_GIT_SSH_MAX_UNAUTHENTICATED_CONNECTIONS",
    ),
    number(
        "git.ssh.max_connection_ms",
        "FORGE_GIT_SSH_MAX_CONNECTION_MS",
    ),
    number(
        "git.ssh.max_auth_attempts",
        "FORGE_GIT_SSH_MAX_AUTH_ATTEMPTS",
    ),
    number(
        "git.ssh.inactivity_timeout_ms",
        "FORGE_GIT_SSH_INACTIVITY_TIMEOUT_MS",
    ),
    // The memory caps of pack-heavy git (`config/git_pack.rs`).
    number(
        "git.pack.window_memory_mib",
        "FORGE_GIT_PACK_WINDOW_MEMORY_MIB",
    ),
    number("git.pack.threads", "FORGE_GIT_PACK_THREADS"),
    number(
        "git.pack.delta_base_cache_mib",
        "FORGE_GIT_PACK_DELTA_BASE_CACHE_MIB",
    ),
    number(
        "git.pack.packed_git_limit_mib",
        "FORGE_GIT_PACK_PACKED_GIT_LIMIT_MIB",
    ),
    number(
        "git.pack.packed_git_window_mib",
        "FORGE_GIT_PACK_PACKED_GIT_WINDOW_MIB",
    ),
    // D5 MR3: how long a deleted project can be restored.
    number(
        "hosting.deletion_grace_days",
        "FORGE_HOSTING_DELETION_GRACE_DAYS",
    ),
    // D5 MR4: the period of the worker's purge task.
    number(
        "hosting.purge_interval_secs",
        "FORGE_HOSTING_PURGE_INTERVAL_SECS",
    ),
    // M3 R2: the mergeability fan-out cap (ADR-0024 §3).
    number(
        "review.mergeability_fanout_max",
        "FORGE_REVIEW_MERGEABILITY_FANOUT_MAX",
    ),
    // The retention of check runs (ADR-0024 O3 note).
    number(
        "review.check_run_retention_days",
        "FORGE_REVIEW_CHECK_RUN_RETENTION_DAYS",
    ),
    // Merge load test 2026-11-17 (F2): jobs the worker runs at once.
    number(
        "review.worker_job_concurrency",
        "FORGE_REVIEW_WORKER_JOB_CONCURRENCY",
    ),
    // Merge load test 2026-11-28 §7 (ADR-0037 Amendment 2026-11-28): the
    // worker's prepare-only slots and the target push's coalescing window.
    number(
        "review.worker_prepare_slots",
        "FORGE_REVIEW_WORKER_PREPARE_SLOTS",
    ),
    number(
        "review.mergeability_coalesce_ms",
        "FORGE_REVIEW_MERGEABILITY_COALESCE_MS",
    ),
    // Plan 18 S4 (ADR-0037 (c)): the path-aware mergeability and its cap.
    boolean("review.path_filter", "FORGE_REVIEW_PATH_FILTER"),
    number("review.paths_max", "FORGE_REVIEW_PATHS_MAX"),
    // Plan 18 S2 (ADR-0037 (a)): the idle job runner's safety-net period.
    number("jobs.safety_poll_ms", "FORGE_JOBS_SAFETY_POLL_MS"),
    // Plan 18 S3 (ADR-0037 (a)): how the merge queue's turns and the
    // auto-merge worker wait when no notification wakes them.
    number(
        "merge_queue.safety_poll_ms",
        "FORGE_MERGE_QUEUE_SAFETY_POLL_MS",
    ),
    number(
        "merge_queue.waiting_safety_poll_ms",
        "FORGE_MERGE_QUEUE_WAITING_SAFETY_POLL_MS",
    ),
    number("merge_queue.workers", "FORGE_MERGE_QUEUE_WORKERS"),
    number(
        "auto_merge.safety_poll_ms",
        "FORGE_AUTO_MERGE_SAFETY_POLL_MS",
    ),
    // Plan 18 S1 (ADR-0037 (b)): the train lint's budget (0: off).
    number(
        "merge_queue.train_lint_budget_ms",
        "FORGE_MERGE_QUEUE_TRAIN_LINT_BUDGET_MS",
    ),
    // Plan 18 S7 (ADR-0037 (b)): the document fast path's batch bounds
    // and the train lint's document index (0: off).
    number(
        "merge_queue.doc_batch_max",
        "FORGE_MERGE_QUEUE_DOC_BATCH_MAX",
    ),
    number("merge_queue.ci_batch_max", "FORGE_MERGE_QUEUE_CI_BATCH_MAX"),
    number(
        "merge_queue.doc_index_bytes",
        "FORGE_MERGE_QUEUE_DOC_INDEX_BYTES",
    ),
    // Plan 18 S9 (ADR-0037 (d) 4): live batches per queue (1: ADR-0030).
    number(
        "merge_queue.speculation_depth",
        "FORGE_MERGE_QUEUE_SPECULATION_DEPTH",
    ),
    // ADR-0037 Amendment 2026-11-29 f: a document queue's train
    // accumulation window (0: off).
    number(
        "merge_queue.doc_train_window_ms",
        "FORGE_MERGE_QUEUE_DOC_TRAIN_WINDOW_MS",
    ),
    // M3 I1c: the feed's seal-sink comparison (ADR-0018 §5; false only in M3).
    boolean(
        "feed.require_sink_compare",
        "FORGE_FEED_REQUIRE_SINK_COMPARE",
    ),
    // M3 O3: the repository maintenance (ADR-0024 "実装で決めたこと（O3）").
    number(
        "maintenance.interval_days",
        "FORGE_MAINTENANCE_INTERVAL_DAYS",
    ),
    text("maintenance.window_start", "FORGE_MAINTENANCE_WINDOW_START"),
    text("maintenance.window_end", "FORGE_MAINTENANCE_WINDOW_END"),
    text(
        "maintenance.window_time_zone",
        "FORGE_MAINTENANCE_WINDOW_TIME_ZONE",
    ),
    number(
        "maintenance.prune_grace_hours",
        "FORGE_MAINTENANCE_PRUNE_GRACE_HOURS",
    ),
    number(
        "maintenance.step_timeout_secs",
        "FORGE_MAINTENANCE_STEP_TIMEOUT_SECS",
    ),
    number(
        "maintenance.fsck_interval_days",
        "FORGE_MAINTENANCE_FSCK_INTERVAL_DAYS",
    ),
    number("maintenance.batch_max", "FORGE_MAINTENANCE_BATCH_MAX"),
    number("maintenance.refs_warn", "FORGE_MAINTENANCE_REFS_WARN"),
    // M3 N1: e-mail notifications (ADR-0016 Amendment N1).
    boolean("notify.enabled", "FORGE_NOTIFY_ENABLED"),
    text("notify.smtp_host", "FORGE_NOTIFY_SMTP_HOST"),
    number("notify.smtp_port", "FORGE_NOTIFY_SMTP_PORT"),
    text("notify.smtp_tls", "FORGE_NOTIFY_SMTP_TLS"),
    text("notify.smtp_ca_file", "FORGE_NOTIFY_SMTP_CA_FILE"),
    text("notify.smtp_username", "FORGE_NOTIFY_SMTP_USERNAME"),
    text(
        "notify.smtp_password_file",
        "FORGE_NOTIFY_SMTP_PASSWORD_FILE",
    ),
    text("notify.from_address", "FORGE_NOTIFY_FROM_ADDRESS"),
    text("notify.from_name", "FORGE_NOTIFY_FROM_NAME"),
    text("notify.default_language", "FORGE_NOTIFY_DEFAULT_LANGUAGE"),
    number(
        "notify.connect_timeout_ms",
        "FORGE_NOTIFY_CONNECT_TIMEOUT_MS",
    ),
    number("notify.send_timeout_ms", "FORGE_NOTIFY_SEND_TIMEOUT_MS"),
    number("notify.max_attempts", "FORGE_NOTIFY_MAX_ATTEMPTS"),
    // M2 MR3: web sessions (ADR-0021 §5, §7, §12).
    text("web.base_url", "FORGE_WEB_BASE_URL"),
    text("web.session_key_file", "FORGE_WEB_SESSION_KEY_FILE"),
    number("web.session_idle_secs", "FORGE_WEB_SESSION_IDLE_SECS"),
    number(
        "web.session_absolute_secs",
        "FORGE_WEB_SESSION_ABSOLUTE_SECS",
    ),
    // M2 MR6: the period of the worker's session purge.
    number(
        "web.session_purge_interval_secs",
        "FORGE_WEB_SESSION_PURGE_INTERVAL_SECS",
    ),
    // A plain-HTTP trial server (ops/gitlab-trial): an http base URL off
    // the loopback, with unprefixed non-Secure cookies.
    boolean("web.allow_insecure_http", "FORGE_WEB_ALLOW_INSECURE_HTTP"),
    // M2 MR4: the OIDC sign-in (ADR-0021 §12).
    text("auth.oidc.issuer", "FORGE_AUTH_OIDC_ISSUER"),
    text("auth.oidc.client_id", "FORGE_AUTH_OIDC_CLIENT_ID"),
    text(
        "auth.oidc.client_secret_file",
        "FORGE_AUTH_OIDC_CLIENT_SECRET_FILE",
    ),
    text("auth.oidc.ca_file", "FORGE_AUTH_OIDC_CA_FILE"),
    text(
        "auth.oidc.employee_number_claim",
        "FORGE_AUTH_OIDC_EMPLOYEE_NUMBER_CLAIM",
    ),
    text("auth.oidc.access_role", "FORGE_AUTH_OIDC_ACCESS_ROLE"),
    // ADR-0021 amendment 2026-11-24: the administrator from the client role.
    text("auth.oidc.admin_role", "FORGE_AUTH_OIDC_ADMIN_ROLE"),
    text("auth.oidc.signing_algs", "FORGE_AUTH_OIDC_SIGNING_ALGS"),
    boolean("auth.oidc.auto_link", "FORGE_AUTH_OIDC_AUTO_LINK"),
    // PFS Keycloak (ADR-0021 amendment 2026-11-17).
    text("auth.oidc.claims_source", "FORGE_AUTH_OIDC_CLAIMS_SOURCE"),
    boolean(
        "auth.oidc.allow_insecure_issuer",
        "FORGE_AUTH_OIDC_ALLOW_INSECURE_ISSUER",
    ),
    text(
        "auth.oidc.link_auth_sources",
        "FORGE_AUTH_OIDC_LINK_AUTH_SOURCES",
    ),
    // ADR-0021 amendment 2026-12-02: the PFS portal's members, pre-provisioned.
    boolean("auth.directory.enabled", "FORGE_AUTH_DIRECTORY_ENABLED"),
    text(
        "auth.directory.members_url",
        "FORGE_AUTH_DIRECTORY_MEMBERS_URL",
    ),
    text("auth.directory.ca_file", "FORGE_AUTH_DIRECTORY_CA_FILE"),
    text("auth.directory.app_code", "FORGE_AUTH_DIRECTORY_APP_CODE"),
    number(
        "auth.directory.interval_secs",
        "FORGE_AUTH_DIRECTORY_INTERVAL_SECS",
    ),
    number(
        "auth.directory.timeout_ms",
        "FORGE_AUTH_DIRECTORY_TIMEOUT_MS",
    ),
    // M3 S2: the HMAC keys of acting for a person (ADR-0025 §5.2).
    text(
        "auth.act_as_hmac_keys_file",
        "FORGE_AUTH_ACT_AS_HMAC_KEYS_FILE",
    ),
    // M3 I2: webhooks (ADR-0016 §8).
    text("webhook.allowed_targets", "FORGE_WEBHOOK_ALLOWED_TARGETS"),
    boolean("webhook.allow_http", "FORGE_WEBHOOK_ALLOW_HTTP"),
    text("webhook.secret_keys_file", "FORGE_WEBHOOK_SECRET_KEYS_FILE"),
    text("webhook.ca_file", "FORGE_WEBHOOK_CA_FILE"),
    // M4 C6: the CI variables' keys (ADR-0013).
    text("ci.secret_keys_file", "FORGE_CI_SECRET_KEYS_FILE"),
    number("ci.artifact_quota_bytes", "FORGE_CI_ARTIFACT_QUOTA_BYTES"),
    // Plan 17 P17-1: the GPU runner's projects and per-project limit.
    text("ci.gpu_eval_projects", "FORGE_CI_GPU_EVAL_PROJECTS"),
    number("ci.gpu_eval_max_running", "FORGE_CI_GPU_EVAL_MAX_RUNNING"),
    // Plan 18 S5: the merge request pipeline on a target move (default off).
    boolean(
        "ci.mr_pipeline_on_target_move",
        "FORGE_CI_MR_PIPELINE_ON_TARGET_MOVE",
    ),
    // The distributed `gstn` binaries (runbook cli-distribution).
    text("clients.dir", "FORGE_CLIENTS_DIR"),
    // ADR-0036: the PFS portal's home widgets and news.
    boolean("portal.enabled", "FORGE_PORTAL_ENABLED"),
    text("portal.registry_url", "FORGE_PORTAL_REGISTRY_URL"),
    boolean("portal.news_enabled", "FORGE_PORTAL_NEWS_ENABLED"),
    text("portal.client_id", "FORGE_PORTAL_CLIENT_ID"),
    text("portal.ca_file", "FORGE_PORTAL_CA_FILE"),
    number("portal.timeout_ms", "FORGE_PORTAL_TIMEOUT_MS"),
    number("portal.max_attempts", "FORGE_PORTAL_MAX_ATTEMPTS"),
    // ADR-0038 §1: the copy of the PFS organisation master.
    boolean("org.master_sync_enabled", "FORGE_ORG_MASTER_SYNC_ENABLED"),
    number(
        "org.master_sync_interval_secs",
        "FORGE_ORG_MASTER_SYNC_INTERVAL_SECS",
    ),
    number("org.master_timeout_ms", "FORGE_ORG_MASTER_TIMEOUT_MS"),
    number("org.master_max_age_hours", "FORGE_ORG_MASTER_MAX_AGE_HOURS"),
    number(
        "org.max_profile_age_hours",
        "FORGE_ORG_MAX_PROFILE_AGE_HOURS",
    ),
    boolean("org.allow_large_shrink", "FORGE_ORG_ALLOW_LARGE_SHRINK"),
    // Plan 16 A3: the agent marketplace's signing keys (ADR-0032, ADR-0013).
    text("agent.signing_keys_file", "FORGE_AGENT_SIGNING_KEYS_FILE"),
    // Plan 16 A5: the parts repository and the MCP allow-list of the publish
    // step's scan (ADR-0032 Amendment A5).
    text("agent.parts_repository", "FORGE_AGENT_PARTS_REPOSITORY"),
    text("agent.mcp_allowed_hosts", "FORGE_AGENT_MCP_ALLOWED_HOSTS"),
    // Plan 16 A5b: the server-decided hook test's digest-pinned image.
    text("agent.hook_test_image", "FORGE_AGENT_HOOK_TEST_IMAGE"),
    // Plan 19 L5-3 (ADR-0039): the local LLM gateway.
    boolean("llm.enabled", "FORGE_LLM_ENABLED"),
    text("llm.endpoint", "FORGE_LLM_ENDPOINT"),
    text("llm.allowed_hosts", "FORGE_LLM_ALLOWED_HOSTS"),
    text("llm.ca_file", "FORGE_LLM_CA_FILE"),
    text("llm.model", "FORGE_LLM_MODEL"),
    number("llm.num_ctx", "FORGE_LLM_NUM_CTX"),
    number("llm.timeout_ms", "FORGE_LLM_TIMEOUT_MS"),
    number("llm.concurrency", "FORGE_LLM_CONCURRENCY"),
    boolean("llm.paused", "FORGE_LLM_PAUSED"),
    text("llm.kanflow_busy_url", "FORGE_LLM_KANFLOW_BUSY_URL"),
    text("llm.kanflow_token_file", "FORGE_LLM_KANFLOW_TOKEN_FILE"),
    number("llm.kanflow_poll_ms", "FORGE_LLM_KANFLOW_POLL_MS"),
    text("llm.keep_alive", "FORGE_LLM_KEEP_ALIVE"),
    // Plan 23 (ADR-0043): the content translation in the `Idle` tier.
    boolean("llm.translate.enabled", "FORGE_LLM_TRANSLATE_ENABLED"),
    text("llm.translate.languages", "FORGE_LLM_TRANSLATE_LANGUAGES"),
    number(
        "llm.translate.chunk_chars",
        "FORGE_LLM_TRANSLATE_CHUNK_CHARS",
    ),
    number(
        "llm.translate.num_predict",
        "FORGE_LLM_TRANSLATE_NUM_PREDICT",
    ),
    number("llm.translate.timeout_ms", "FORGE_LLM_TRANSLATE_TIMEOUT_MS"),
    number(
        "llm.translate.duty_day_percent",
        "FORGE_LLM_TRANSLATE_DUTY_DAY_PERCENT",
    ),
    number(
        "llm.translate.duty_night_percent",
        "FORGE_LLM_TRANSLATE_DUTY_NIGHT_PERCENT",
    ),
    boolean(
        "llm.translate.daytime_without_gate",
        "FORGE_LLM_TRANSLATE_DAYTIME_WITHOUT_GATE",
    ),
    text(
        "llm.translate.night_window",
        "FORGE_LLM_TRANSLATE_NIGHT_WINDOW",
    ),
    number(
        "llm.translate.quiet_after_secs",
        "FORGE_LLM_TRANSLATE_QUIET_AFTER_SECS",
    ),
    number(
        "llm.translate.daily_gpu_seconds",
        "FORGE_LLM_TRANSLATE_DAILY_GPU_SECONDS",
    ),
    text(
        "llm.translate.slowdown_factor",
        "FORGE_LLM_TRANSLATE_SLOWDOWN_FACTOR",
    ),
    number(
        "llm.translate.backfill_days",
        "FORGE_LLM_TRANSLATE_BACKFILL_DAYS",
    ),
    // M4 C11: deployments over SSH (ADR-0031).
    text("deploy.ssh_key_file", "FORGE_DEPLOY_SSH_KEY_FILE"),
    text("deploy.ssh_program", "FORGE_DEPLOY_SSH_PROGRAM"),
    text("deploy.allowed_networks", "FORGE_DEPLOY_ALLOWED_NETWORKS"),
    number(
        "deploy.connect_timeout_secs",
        "FORGE_DEPLOY_CONNECT_TIMEOUT_SECS",
    ),
    number(
        "deploy.script_timeout_secs",
        "FORGE_DEPLOY_SCRIPT_TIMEOUT_SECS",
    ),
    number(
        "deploy.health_timeout_secs",
        "FORGE_DEPLOY_HEALTH_TIMEOUT_SECS",
    ),
    number(
        "webhook.delivery_retention_days",
        "FORGE_WEBHOOK_DELIVERY_RETENTION_DAYS",
    ),
    // M3 O2: the push mirror to GitLab (ADR-0024 Amendment O2).
    text("mirror.credentials_dir", "FORGE_MIRROR_CREDENTIALS_DIR"),
    text("mirror.allowed_hosts", "FORGE_MIRROR_ALLOWED_HOSTS"),
    boolean("mirror.allow_http", "FORGE_MIRROR_ALLOW_HTTP"),
    text("mirror.ca_file", "FORGE_MIRROR_CA_FILE"),
    number("mirror.push_timeout_secs", "FORGE_MIRROR_PUSH_TIMEOUT_SECS"),
    number("mirror.lag_alert_secs", "FORGE_MIRROR_LAG_ALERT_SECS"),
    // M3 O1: forge backup / restore (ADR-0019 Amendment plan 11 P1).
    text("backup.dir", "FORGE_BACKUP_DIR"),
    text("backup.key_file", "FORGE_BACKUP_KEY_FILE"),
    number("backup.generations", "FORGE_BACKUP_GENERATIONS"),
    text("backup.state_copy_dir", "FORGE_BACKUP_STATE_COPY_DIR"),
    number(
        "backup.state_copy_interval_secs",
        "FORGE_BACKUP_STATE_COPY_INTERVAL_SECS",
    ),
    text("backup.pgbackrest_bin", "FORGE_BACKUP_PGBACKREST_BIN"),
    text("backup.pgbackrest_stanza", "FORGE_BACKUP_PGBACKREST_STANZA"),
    number("backup.db_timeout_secs", "FORGE_BACKUP_DB_TIMEOUT_SECS"),
    number("backup.repo_timeout_secs", "FORGE_BACKUP_REPO_TIMEOUT_SECS"),
    number("backup.max_age_hours", "FORGE_BACKUP_MAX_AGE_HOURS"),
];
