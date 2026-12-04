//! `forge serve` — run the HTTP server (Web, REST API; Smart HTTP from M1
//! phase 9) until SIGINT / SIGTERM, then finish in-flight requests within the
//! shutdown grace period.
//!
//! Before binding, the database is connected and its schema checked
//! (ADR-0014): pending, newer, edited or dirty migrations stop the start
//! with `FG-DB-0004` — `serve` never migrates.
//!
//! The database is injected into forge-web twice through forge-core traits
//! (forge-web does not depend on forge-db): as the readiness probe and as
//! the token authenticator (`forge_db::tokens::authenticate`, ADR-0019 §7),
//! and as the dispatcher's lookups (`forge_db::resolve`: path → namespace
//! and project by id, ADR-0015 MR3 / MR4), and as the list routes' page
//! loaders (`forge_db::lists`, M1 phase 8b MR7b) with the cursor keys of
//! `api.cursor_keys_file` — required: `serve` does not start without them
//! (`FG-SYS-0002`).
//!
//! Web sessions (M2 MR3, ADR-0021 §5–§6): `web.base_url` is required (the
//! origin of the CSRF check), `web.session_key_file` is read before the
//! server binds when it is set (a broken file stops the start,
//! `FG-SYS-0002`), and the database is the session authenticator
//! (`forge_db::sessions::SessionStore`, `web.session_idle_secs`), behind
//! the same permits as the token lookups.
//!
//! OIDC sign-in (M2 MR4, ADR-0021 §3, §11): with `auth.oidc` configured,
//! `web.session_key_file` is required (`FG-SYS-0002 reason=missing`), the
//! settings (and `auth.oidc.ca_file`) are read before the server binds, and
//! the discovery document is prefetched in the background (a failing
//! provider is a warning: signed-in sessions keep working, the first
//! sign-in tries again). Without it the login routes are `FG-AUTH-0018`.
//!
//! Logout and refresh (M2 MR5, ADR-0021 §7, §8): with `auth.oidc` the
//! session authenticator is wrapped in `forge_oidc::RefreshingSessions`
//! (the 5-minute refresh check), and the shell's CSP `form-action` allows
//! the issuer's origin (the logout form's 303).
//!
//! Smart HTTP (M1 phase 9 MR3): `storage.root` is required; git runs from
//! `PATH` with HOME pinned to the storage root (as the worker does), its
//! stream pools and timeouts from `git.http.*`, the version checked
//! (≥ 2.38, `FG-GIT-0001`) before the server binds.
//!
//! SSH (M4 C13, ADR-0033): with `git.ssh.enabled` the host key
//! (`git.ssh.host_key_file`) is read before anything binds (a missing or
//! broken key stops the start, `FG-SYS-0002`; `forge serve` never makes
//! one), and the SSH listener (`git.ssh.bind`) serves git over the same
//! router as HTTP. Both stop on the same signal. An SSH listener that ends
//! while HTTP still serves is `FG-GIT-0036 reason=server_stopped`.

use std::sync::Arc;
use std::time::Duration;

use forge_core::config::{Config, DatabaseConfig, GitHttpConfig};
use forge_core::readiness::ReadinessProbe;
use forge_core::{Authenticator, SessionAuthenticator};
use forge_db::{Db, MIGRATOR};
use forge_errors::{ErrorCode, ForgeError};
use forge_git::{Git, GitConfig, StorageRoot};
use forge_web::{
    AppConfig, AppState, BoundedAuthenticator, GitHttpLimits, Lists, Lookups, ServerLimits,
    SmartHttp,
};

use crate::runtime::block_on;

pub fn serve(bind: &str, cfg: &Config) -> Result<String, ForgeError> {
    let database = &cfg.database;
    // The server process must not hold the migration or maintenance
    // credentials (ADR-0018): their password files belong to other configs.
    database.reject_privileged_logins()?;
    let storage = StorageRoot::open(cfg.storage_root()?)?;
    // M3 O1: nothing is served before `forge restore finish` revoked the
    // restored credentials (FG-SYS-0009 restore_pending).
    crate::restore::refuse_if_pending(storage.path())?;
    // The list routes seal their cursors with these keys (M1 phase 8b
    // MR7b): read once, before anything binds — missing or invalid is
    // FG-SYS-0002 config_key=api.cursor_keys_file (runbook config-invalid).
    let cursor_keys = Arc::new(cfg.api.require_cursor_keys()?);
    // M3 S2 (ADR-0025 §5.2): the act-as keys, when configured. A file that
    // cannot be read, is malformed or has not exactly one active key stops
    // the start (FG-SYS-0002 config_key=auth.act_as_hmac_keys_file); no
    // file: acting for a person is off (act_as_not_configured, doctor
    // act_as.keys).
    let act_as_keys = cfg.auth.act_as_keys()?;
    if act_as_keys.is_none() {
        tracing::info!("forge.serve.act_as_disabled");
    }
    // M2 MR3: the origin every state-changing browser request must name,
    // and the session keys (used by the login, MR4) checked now, before
    // anything binds.
    let base_url = cfg.web.require_base_url()?;
    let web_origin = base_url.origin().to_owned();
    let plain_http = base_url.is_plain_http();
    let plain_http_port = plain_http.then(|| base_url.port());
    if plain_http {
        // web.allow_insecure_http: a trial server only. Loud at every start.
        tracing::warn!(
            origin = %web_origin,
            reason = "web_allow_insecure_http",
            "forge.serve.plain_http"
        );
    }
    if let Some(keys) = cfg.web.session_keys()? {
        tracing::info!(kids = ?keys.kids(), "forge.serve.session_keys_loaded");
    }
    // M3 I2: the webhooks' secret keys (optional: without them a webhook
    // cannot be created, FG-SYS-0002 reason=missing on that route); a bad
    // file stops the start.
    let webhook_keys = cfg.webhook.secret_keys()?.map(Arc::new);
    // M4 C6: the CI variables' keys (optional: without them no variable
    // can be set and a job that asks for secrets fails with FG-CI-0016);
    // a bad file stops the start.
    let ci_secret_keys = cfg.ci.secret_keys()?.map(Arc::new);
    let artifact_quota = cfg.ci.artifact_quota_bytes;
    // M4 C13: the SSH host key, read before anything binds.
    let ssh = if cfg.git_ssh.enabled {
        let path = cfg.git_ssh.host_key_file.as_deref().ok_or_else(|| {
            ForgeError::new(ErrorCode::ConfigInvalid)
                .with_context("config_key", forge_core::config::git_ssh::HOST_KEY_FILE_KEY)
                .with_context("reason", "missing")
        })?;
        let key = forge_web::ssh::load_host_key(path)?;
        let public = forge_web::ssh::SshPublicInfo {
            clone_host: ssh_clone_host(cfg, &web_origin),
            host_key_fingerprints: vec![key.fingerprint().to_owned()],
        };
        Some((key, public))
    } else {
        None
    };
    // Plan 17 P17-1: the projects that may use the GPU runner.
    let gpu_eval = cfg.ci.gpu_eval.clone(); // clone: moved into the pipelines
    block_on(async {
        let smart_http = smart_http(storage, &cfg.git_http, cfg.git_pack)?;
        forge_git::version::detect(&smart_http.git).await?;
        // ADR-0036: the business changes stage portal news only when on.
        let db = Db::connect(database)
            .await?
            .with_portal_news(crate::portal::news_policy(cfg)?)
            .with_org_ages(crate::portal::org_ages(cfg));
        forge_db::check_schema(&db, &MIGRATOR).await?;
        // ADR-0038 §4: the org bindings' SQL reads the maximum ages there.
        forge_db::org_bindings::publish_ages(&db).await?;
        // Plan 18 S2: the job runners and the runner long poll of this
        // process wait on its wake hub (attached before the first clone).
        let (db, wake_hub) = crate::wake::attach(db, cfg)?;
        // Pushes load their protection snapshot from, and are recorded in,
        // the database (forge-web reads both through forge-core traits).
        let smart_http = smart_http
            .with_push(Arc::new(db.clone()), Arc::new(db.clone()))
            // 2026-11-12: the one-time history import allowance (operator CLI).
            .with_history_imports(Arc::new(db.clone())); // clone: the pool handle is shared
        let push_tasks = smart_http.push_tasks();
        // Plan 18 S3 (`forge_refs`): the ref writes made through this
        // browser are announced to the other processes, and theirs drop
        // its caches (`serve_refs`).
        let refs_tasks = crate::serve_refs::spawn(&db, &wake_hub, &smart_http.browse);
        // M3 R4 (ADR-0024 §4.2): the merge job runs here, next to the browse
        // cache its ref writes invalidate (`serve_merges`).
        let merger = Arc::new(
            forge_review::Merger::new(
                db.clone(),                 // clone: the pool handle is shared
                smart_http.git.clone(),     // clone: Arc handles
                smart_http.storage.clone(), // clone: the root path
            )
            .with_browser(smart_http.browse.clone()) // clone: shares the ref cache
            // Plan 18 S4: a landing's record says what it changed
            // (`review.path_filter` / `review.paths_max`; off: no paths).
            .with_paths(cfg.review.path_filter_max()),
        );
        // M4 C8 (ADR-0030 §13): the merge queue's worker, next to the merges
        // (its landing writes the target branches under the same lock). M4
        // close: forge/risk's rules (forge-checks) judge the merge result of
        // its auto-merge entries before a train lands.
        let merge_result_risk = Arc::new(forge_checks::risk::Risk::new(
            db.clone(),                 // clone: the pool handle is shared
            smart_http.git.clone(),     // clone: Arc handles
            smart_http.storage.clone(), // clone: the root path
            smart_http.browse.clone(),  // clone: shares the ref cache
            Arc::new(db.clone()),       // clone: the same Db loads projects
        ));
        let mut queue = forge_review::MergeQueue::new(
            forge_review::Merger::clone(&merger),
            format!("serve-{}", forge_core::RequestId::generate()),
            merge_result_risk,
        );
        // Plan 18 S1 (ADR-0037 (b)): the documents of a train's tree are
        // linted before it lands. `merge_queue.train_lint_budget_ms = 0`
        // injects nothing — the gate is off, logged by the spawn below.
        if let Some(train_lint_budget) = cfg.merge_queue.train_lint_budget() {
            let mut lint = forge_checks::train_lint::TrainLint::new(
                db.clone(),                 // clone: the pool handle is shared
                smart_http.git.clone(),     // clone: Arc handles
                smart_http.storage.clone(), // clone: the root path
                smart_http.browse.clone(),  // clone: shares the ref cache
            );
            // Plan 18 S7: the content-addressed document index
            // (`merge_queue.doc_index_bytes = 0`: every tree read whole).
            if let Some(bytes) = cfg.merge_queue.doc_index_bytes() {
                lint = lint.with_doc_index(bytes);
            }
            queue = queue
                .with_limits(forge_review::QueueLimits {
                    train_lint_budget,
                    ..forge_review::QueueLimits::default()
                })
                .with_train_lint(Arc::new(lint));
        }
        // Plan 18 S3: `merge_queue.workers` turns, woken instead of polling.
        let queue_tasks = crate::serve_merge_queue::spawn(queue, &cfg.merge_queue);
        // M4 C10 (plan 04 M-4): the system's revert drafts after a failed
        // target pipeline write a branch: here, next to the browse cache.
        let revert_tasks = crate::serve_reverts::spawn(
            &db,
            Arc::new(
                forge_review::Reverter::new(
                    db.clone(),                 // clone: the pool handle is shared
                    smart_http.git.clone(),     // clone: Arc handles
                    smart_http.storage.clone(), // clone: the root path
                )
                .with_browser(smart_http.browse.clone()), // clone: shares the ref cache
            ),
            // Plan 17 P17-6: the nightly baseline candidate writes a branch too.
            Arc::new(crate::serve_ai_baseline::BaselineCandidateHandler::new(
                db.clone(), // clone: the pool handle is shared
                forge_pipelines::artifacts::ArtifactStore::new(smart_http.storage.path()),
                smart_http.browse.clone(), // clone: shares the ref cache
                forge_review::BaselineProposer::new(
                    db.clone(),                 // clone: the pool handle is shared
                    smart_http.git.clone(),     // clone: Arc handles
                    smart_http.storage.clone(), // clone: the root path
                )
                .with_browser(smart_http.browse.clone()), // clone: shares the ref cache
            )?),
            // Plan 16 A9: the agent configuration's update merge requests
            // (asked, or after a revocation) write a branch too.
            Arc::new(crate::serve_agent_updates::AgentUpdateHandler::new(
                forge_marketplace::AgentUpdater::new(
                    forge_marketplace::Marketplace::new(
                        db.clone(),                // clone: the pool handle is shared
                        smart_http.browse.clone(), // clone: shares the ref cache
                        cfg.agent.clone(),         // clone: the updater owns its settings
                    ),
                    smart_http.git.clone(),     // clone: Arc handles
                    smart_http.storage.clone(), // clone: the root path
                    // forge-review opens the merge request (the branch
                    // checks read the same browse API and ref cache).
                    Arc::new(crate::serve_agent_updates::ReviewOpener(
                        forge_review::Review::new(
                            db.clone(),                          // clone: the pool handle is shared
                            Arc::new(smart_http.browse.clone()), // clone: shares the ref cache
                        ),
                    )),
                ),
            )?),
        )?;
        // M4 C14 (ADR-0017 Amendment C14): the deterministic autofix lands
        // the bot's commit on source branches: here, next to the browse
        // cache; its bundles are CI artifacts (forge-pipelines' store).
        let artifact_store =
            forge_pipelines::artifacts::ArtifactStore::new(smart_http.storage.path());
        let autofix_tasks = crate::serve_autofix::spawn(Arc::new(
            forge_review::Autofixer::new(
                db.clone(),                 // clone: the pool handle is shared
                smart_http.git.clone(),     // clone: Arc handles
                smart_http.storage.clone(), // clone: the root path
                Arc::new(move |project, id| artifact_store.file(project, id)),
            )
            .with_browser(smart_http.browse.clone()), // clone: shares the ref cache
        ));
        // M4 C9: the auto-merge worker queues mergeable merge requests of
        // `full` / `conditional` projects as the auto-merge principal. The
        // same Review serves the routes.
        let review = forge_review::Review::new(
            db.clone(),                          // clone: the pool handle is shared
            Arc::new(smart_http.browse.clone()), // clone: shares the ref cache
        )
        // Plan 23: the content translations' settings (the reader chunks
        // as the worker does).
        .with_translation(forge_review::translations::TranslateSettings {
            enabled: cfg.llm.enabled && cfg.llm.translate.enabled,
            chunk_chars: usize::try_from(cfg.llm.translate.chunk_chars)
                .unwrap_or(forge_core::llm::translate::MAX_CHUNK_CHARS),
            languages: cfg.llm.translate.languages.clone(), // clone: the reader owns it
        })
        // M3 R1b: the administrator's purge deletes version refs with the
        // same git and storage, and drops the same browse caches.
        .with_version_refs(
            forge_review::VersionRefs::new(
                smart_http.git.clone(),     // clone: Arc handles
                smart_http.storage.clone(), // clone: the root path
            )
            .with_browser(smart_http.browse.clone()), // clone: shares the ref cache
        )
        // M3 R3: inline positions and `outdated` read the versions' diffs
        // through the same browse API (reach checks, limits).
        .with_diffs(Arc::new(smart_http.browse.clone())) // clone: shares the caches
        // M3 R5: the approval evaluation's git reads (changed paths, the
        // range, the target's CODEOWNERS).
        .with_review_git(
            forge_review::approvals::ReviewGit::new(
                smart_http.git.clone(),     // clone: Arc handles
                smart_http.storage.clone(), // clone: the root path
            )
            // ADR-0037 Amendment 2026-11-30 k: the changed-path diffs
            // through a long-lived `cat-file` of its own (a small pool and
            // cache; the routes' browser keeps its slots for the pages).
            .with_browser(forge_git::browse::Browser::new(
                smart_http.git.clone(),     // clone: the browser owns its handles
                smart_http.storage.clone(), // clone: as git
                forge_git::browse::BrowseLimits {
                    batch_max_repos: 8,
                    object_cache_bytes: 4 * 1024 * 1024,
                    ..forge_git::browse::BrowseLimits::default()
                },
            )),
        )
        // M3 C1 (ADR-0024 §11): the merge status reads the head's check
        // runs from the database (the request and the merge job read them
        // in the gate's transaction).
        .with_check_results(Arc::new(db.clone())); // clone: the pool handle is shared
        let auto_merge_tasks = crate::serve_auto_merge::spawn(
            forge_review::AutoMerger::new(
                review.clone(),                       // clone: shares the pool and caches
                forge_review::Merger::clone(&merger), // clone: shares git and storage
            ),
            cfg.auto_merge.safety_poll(), // plan 18 S3: the sweep's period
        );
        let merge_tasks = crate::serve_merges::spawn(&db, merger)?;
        let oidc = crate::oidc::service(cfg, &db)?;
        let mut state = app_state(&db, database, cfg.web.session_idle, oidc.as_ref())
            .with_web_origin(&web_origin)
            // Plan 24 P2 review: the client behind the reverse proxy.
            .with_trusted_proxies(&cfg.server.trusted_proxies)
            // D5 MR3: the deletion grace period (`hosting.deletion_grace_days`).
            .with_hosting(
                forge_hosting::Hosting::new(db.clone()) // clone: the pool handle is shared
                    .with_deletion_grace(cfg.hosting.deletion_grace),
            )
            // M3 R1a (ADR-0024): merge requests; the branch checks read the
            // browse API's refs (the same Browser and ref cache, so a push's
            // invalidation is seen).
            // M3 R1b: the administrator's purge deletes version refs with
            // the same git and storage, and drops the same browse caches.
            .with_review(review)
            // M3 C1: the Checks API; a report's commit must be reachable
            // through the same browse API (reach checks, limits, caches).
            .with_checks(forge_checks::Checks::new(
                db.clone(),                          // clone: the pool handle is shared
                Arc::new(smart_http.browse.clone()), // clone: shares the ref cache
            ))
            // M4 C2: CI pipelines; a manual run reads `.forge-ci.yml` and
            // measures the commit's confidential mark through the same
            // browse API (limits, caches).
            .with_pipelines({
                let pipelines = forge_pipelines::Pipelines::new(
                    db.clone(),                // clone: the pool handle is shared
                    smart_http.browse.clone(), // clone: shares the ref cache
                    Arc::new(crate::ci_marks::ConfidentialMeter::new(
                        smart_http.browse.clone(), // clone: as above
                    )),
                );
                // M4 C6: the artifact files under the storage root.
                let pipelines = pipelines
                    .with_artifacts(
                        forge_pipelines::artifacts::ArtifactStore::new(smart_http.storage.path())
                            .with_quota(artifact_quota),
                    )
                    .with_gpu_eval(gpu_eval);
                match &ci_secret_keys {
                    Some(keys) => pipelines.with_secret_keys(Arc::clone(keys)),
                    None => pipelines,
                }
            })
            // Plan 19 L5-7b: the stored incident diagnoses (read-only).
            .with_diagnoses(forge_llm::diagnoses::Diagnoses::new(
                db.clone(), // clone: the pool handle is shared
            ))
            // M4 C11: deployments (the routes; the worker runs them).
            .with_deploy(
                forge_deploy::Deploy::new(
                    db.clone(), // clone: the pool handle is shared
                    Arc::new(forge_deploy::GitCommits::new(
                        db.clone(),                // clone: as above
                        smart_http.browse.clone(), // clone: shares the ref cache
                    )),
                    crate::worker::deploy::target_policy(cfg),
                )
                // Plan 17 P17-7: pfs-ai-bundle releases read the tag and the
                // bundle files through the same browse API and sign with
                // `agent.signing_keys_file` at the release step only.
                .with_bundles(
                    Arc::new(forge_deploy::GitBundles::new(
                        db.clone(),                // clone: the pool handle is shared
                        smart_http.browse.clone(), // clone: shares the ref cache
                    )),
                    cfg.agent.signing_keys_file.clone(), // clone: the service owns its path
                ),
            )
            // Plan 16 A5: the agent marketplace reads the parts repository
            // through the same browse API (limits, caches) and signs with
            // `agent.signing_keys_file` at publication only.
            .with_marketplace(forge_marketplace::Marketplace::new(
                db.clone(),                // clone: the pool handle is shared
                smart_http.browse.clone(), // clone: shares the ref cache
                cfg.agent.clone(),         // clone: the marketplace owns its settings
            ))
            // M3 I1c: the integrations' event feed seals its cursors with
            // the same keys as the lists (another purpose, so neither opens
            // the other's).
            .with_feed(forge_integ::Feed::new(
                db.clone(),               // clone: the pool handle is shared
                Arc::clone(&cursor_keys), // clone: the keys are shared with the lists
            ))
            // M3 S2: acting for a person (kanflow's approvals, ADR-0025).
            .with_act_as(forge_integ::ActAs::new(
                db.clone(), // clone: the pool handle is shared
                act_as_keys,
            ))
            // M3 I2: project webhooks (the operator's target policy and
            // secret keys).
            .with_webhooks(forge_integ::webhooks::Webhooks::new(
                db.clone(),                 // clone: the pool handle is shared
                cfg.webhook.policy.clone(), // clone: the routes own their policy
                webhook_keys,
            ))
            // M3 O2: the push mirror's administration (the operator's
            // mirror policy and credential directory).
            .with_push_mirrors(forge_integ::mirror::PushMirrors::new(
                db.clone(),         // clone: the pool handle is shared
                cfg.mirror.clone(), // clone: the routes own their mirror config
            ))
            // M3 N1: a person's own notification settings (always: the
            // routes are cheap and the settings are kept even while mail is
            // off, so turning mail on later honours them).
            .with_notifications(forge_notify::Settings::new(db.clone())) // clone: the pool handle is shared
            .with_smart_http(smart_http)
            .with_lists(
                Lists::new(
                    Arc::new(db.clone()),
                    Arc::new(db.clone()), // clone: the pool handle is shared
                    cursor_keys,
                )
                .with_api_config(&cfg.api)
                // Plan 20 K3: the search reads (it shares the list caps).
                .with_search(Arc::new(db.clone())), // clone: the pool handle is shared
            );
        // The `gstn` CLI distribution (runbook cli-distribution).
        match clients_dir(cfg) {
            Ok(dir) => {
                tracing::info!(dir = %dir.display(), "forge.serve.clients_dir");
                state = state.with_clients(forge_web::routes::clients::ClientDist::new(dir));
            }
            Err(e) => forge_core::telemetry::log_failure(&e, &forge_core::RequestId::generate()),
        }
        // ADR-0036: the portal's widget routes verify with the sign-in.
        if let Some(portal) = crate::portal::widgets(cfg, oidc.as_ref()) {
            tracing::info!(
                portal_client = %cfg.portal.client_id,
                "forge.serve.portal_widgets_enabled"
            );
            state = state.with_portal(portal);
        } else if cfg.portal.enabled {
            tracing::warn!(
                error_code = forge_errors::ErrorCode::ConfigInvalid.id(),
                config_key = "portal.enabled",
                reason = "needs_auth_oidc",
                "forge.serve.portal_widgets_disabled"
            );
        }
        match oidc {
            Some(oidc) => {
                tracing::info!(issuer = oidc.issuer(), "forge.serve.oidc_enabled");
                let prefetch = Arc::clone(&oidc);
                // Not awaited by the server: the prefetch logs its own
                // failures and ends after three attempts. A panic or
                // cancellation of the task is logged here once.
                let task = tokio::spawn(async move { prefetch.prefetch().await });
                tokio::spawn(async move {
                    if let Err(e) = task.await {
                        forge_core::telemetry::log_failure(
                            &ForgeError::new(forge_errors::ErrorCode::Internal)
                                .with_context("reason", "oidc_prefetch_task")
                                .with_context("panicked", e.is_panic()),
                            &forge_core::RequestId::generate(),
                        );
                    }
                });
                state = state.with_oidc(oidc);
            }
            None => tracing::warn!(
                reason = "auth_oidc_not_configured",
                "forge.serve.oidc_disabled"
            ),
        }
        if let Some((_, public)) = &ssh {
            state = state.with_ssh_info(public.clone()); // clone: the server keeps it too
        }
        let authenticator = Arc::clone(&state.authenticator); // clone: the SSH server shares it
        let router = forge_web::app(
            state,
            AppConfig {
                plain_http_port,
                ..app_config_for(database, &cfg.git_http, &cfg.server.limits)
            },
        )?;
        let listener = forge_web::server::bind(bind).await?;
        // One signal stops both servers.
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        tokio::spawn(async move {
            forge_web::server::shutdown_signal().await;
            stop_tx.send_replace(true);
        });
        let stopped = |mut rx: tokio::sync::watch::Receiver<bool>| async move {
            // A dropped sender also stops (it only drops after the signal).
            let _ = rx.wait_for(|stop| *stop).await; // ignore: see above
        };
        let ssh_task = match ssh {
            Some((key, public)) => {
                let ssh_listener = forge_web::ssh::bind(&cfg.git_ssh.bind).await?;
                tracing::info!(
                    bind = cfg.git_ssh.bind.as_str(),
                    host_key = key.fingerprint(),
                    clone_host = public.clone_host.as_str(),
                    "forge.serve.ssh_listening"
                );
                let server = forge_web::ssh::SshServer::new(
                    router.clone(), // clone: the same routes serve SSH
                    authenticator,
                    &key,
                    public,
                    forge_web::ssh::SshLimits::from_config(&cfg.git_ssh, &cfg.git_http),
                );
                let until = stopped(stop_rx.clone()); // clone: one receiver per server
                Some(tokio::spawn(forge_web::ssh::serve(
                    ssh_listener,
                    server,
                    until,
                )))
            }
            None => None,
        };
        tracing::info!(
            bind,
            version = env!("CARGO_PKG_VERSION"),
            db_target = %db.target(),
            "forge.serve.listening"
        );
        let served = forge_web::server::serve(
            listener,
            router,
            ServerLimits::from_config(&cfg.server.limits),
            stopped(stop_rx),
        )
        .await;
        if let Some(task) = ssh_task {
            let ended = if task.is_finished() {
                // It ended before the signal: SSH was down meanwhile.
                Some("server_stopped")
            } else {
                None
            };
            match tokio::time::timeout(SSH_SHUTDOWN_WAIT, task).await {
                Ok(Ok(Ok(()))) if ended.is_none() => {}
                outcome => forge_core::telemetry::log_failure(
                    &ForgeError::new(ErrorCode::SshTransportFailed)
                        .with_context("reason", ended.unwrap_or("server_stopped"))
                        .with_context("outcome", format!("{outcome:?}")),
                    &forge_core::RequestId::generate(),
                ),
            }
        }
        // The merge in progress gets its grace, then is released (an
        // `executing` attempt is the reconciliation's after the restart).
        // A task that panicked or did not end in time is logged there.
        auto_merge_tasks.stop(MERGE_SHUTDOWN_WAIT).await;
        queue_tasks.stop(MERGE_SHUTDOWN_WAIT).await;
        revert_tasks.stop(MERGE_SHUTDOWN_WAIT).await;
        autofix_tasks.stop(MERGE_SHUTDOWN_WAIT).await;
        merge_tasks.stop(MERGE_SHUTDOWN_WAIT).await;
        // A receive-pack whose body was complete runs on in its own task
        // (and records the push afterwards): let it finish before the
        // runtime and the database pool go away.
        if !push_tasks.wait_idle(PUSH_SHUTDOWN_WAIT).await {
            forge_core::telemetry::log_failure(
                &forge_errors::ForgeError::new(forge_errors::ErrorCode::ServeFailed)
                    .with_context("operation", "push_tasks_pending")
                    .with_context("running", push_tasks.running())
                    .with_context("wait_ms", PUSH_SHUTDOWN_WAIT.as_millis()),
                &forge_core::RequestId::generate(),
            );
        }
        // Every ref writer has stopped: what they noted is announced, then
        // the `forge_refs` tasks end — before the hub and the pools do.
        refs_tasks.stop(crate::serve_refs::STOP_WAIT).await;
        crate::wake::stop(&wake_hub).await;
        db.close().await;
        served?;
        tracing::info!("forge.serve.stopped");
        Ok(String::new())
    })
}

/// How long a shutdown waits for the SSH listener (it waits for its own
/// connections up to 10 s).
const SSH_SHUTDOWN_WAIT: std::time::Duration = std::time::Duration::from_secs(15);

/// The `host:port` SSH clone URLs show: `git.ssh.clone_host`, else the host
/// of `web.base_url` with the port of `git.ssh.bind`.
fn ssh_clone_host(cfg: &Config, web_origin: &str) -> String {
    if let Some(host) = &cfg.git_ssh.clone_host {
        return host.clone(); // clone: the config keeps its value
    }
    let without_scheme = web_origin
        .split_once("://")
        .map_or(web_origin, |(_, rest)| rest);
    let host = match without_scheme.strip_prefix('[') {
        // [v6]:port → [v6]
        Some(rest) => rest
            .split_once(']')
            .map_or(without_scheme.to_owned(), |(v6, _)| format!("[{v6}]")),
        None => without_scheme
            .rsplit_once(':')
            .map_or(without_scheme, |(h, _)| h)
            .to_owned(),
    };
    format!("{host}:{}", cfg.git_ssh.port())
}

/// How long a shutdown waits for the merge runner (its grace, the abort
/// wait and the hand-back of the job).
const MERGE_SHUTDOWN_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// How long a shutdown waits for running pushes (their git, then their
/// record: 30 s of retries at most).
const PUSH_SHUTDOWN_WAIT: std::time::Duration = std::time::Duration::from_secs(90);

/// git for the Smart HTTP routes: `git` from `PATH`, HOME = the storage
/// root (only forge writes it; no user or shared config applies), stream
/// pools and timeouts from `git.http.*`.
fn smart_http(
    storage: StorageRoot,
    limits: &GitHttpConfig,
    pack: forge_core::config::GitPackConfig,
) -> Result<SmartHttp, ForgeError> {
    let mut git = GitConfig::new("git", storage.path());
    // `git.pack.*`: the memory caps of upload-pack / receive-pack.
    git.pack = pack;
    // u32 → usize: lossless on the supported (32/64-bit) targets.
    git.max_streams = usize::try_from(limits.max_streams).unwrap_or(usize::MAX);
    git.max_streams_per_principal =
        usize::try_from(limits.max_streams_per_principal).unwrap_or(usize::MAX);
    git.stream_idle_timeout = limits.idle_timeout;
    git.stream_timeout_total = limits.timeout;
    // A user's streams over their cap wait this long (2026-11-17 F4).
    git.principal_wait = limits.busy_wait;
    let smart = SmartHttp::new(Git::new(git), storage, GitHttpLimits::from_config(limits));
    // M3 X8: the push checks run this binary's `forge hook pre-receive`.
    // Without a usable path to it, or with a hooks directory forge did not
    // write, the server does not start (X8 review: never push unchecked).
    let exe = std::env::current_exe().map_err(|e| {
        ForgeError::new(ErrorCode::PushCheckFailed)
            .with_context("reason", "exe_unknown")
            .with_source(e)
    })?;
    smart.with_push_checks(exe)
}

/// The server's state: the database as readiness probe and as token and
/// session authenticator, together bounded to [`auth_permits`] concurrent
/// lookups; `session_idle` is `web.session_idle_secs`. With `oidc` the
/// sessions also run the 5-minute refresh check (M2 MR5, ADR-0021 §7)
/// outside those permits: the provider call holds no database connection.
fn app_state(
    db: &Db,
    database: &DatabaseConfig,
    session_idle: Duration,
    oidc: Option<&Arc<forge_oidc::Oidc>>,
) -> AppState {
    // clone: the pool handle is shared (Arc inside)
    let probe: Arc<dyn ReadinessProbe> = Arc::new(db.clone());
    let bounded = BoundedAuthenticator::new(Arc::new(db.clone()), auth_permits(database));
    let mut store = forge_db::sessions::SessionStore::new(db.clone(), session_idle);
    if oidc.is_some() {
        // The refresh check decides before a due session's activity is
        // recorded (RefreshingSessions touches after a Continue).
        store = store.deferring_touch_to_refresh_check();
    }
    let mut sessions: Arc<dyn SessionAuthenticator> = Arc::new(bounded.sessions(Arc::new(store)));
    if let Some(oidc) = oidc {
        sessions = Arc::new(forge_oidc::RefreshingSessions::new(
            sessions,
            Arc::clone(oidc),
        ));
    }
    let authenticator: Arc<dyn Authenticator> = Arc::new(bounded);
    let lookups = Lookups {
        namespaces: Arc::new(db.clone()),
        projects: Arc::new(db.clone()),
    };
    AppState::new(
        env!("CARGO_PKG_VERSION"),
        vec![probe],
        authenticator,
        lookups,
    )
    .with_sessions(sessions)
    .with_probe_timeout(probe_timeout_for(database))
    .with_lookup_timeout(lookup_timeout_for(database))
    // The group / project writes (M1 phase 8b MR7a).
    .with_hosting(forge_hosting::Hosting::new(db.clone()))
}

/// One lookup is one statement on the read pool: acquire, then the
/// statement (bounded by the session's `statement_timeout`). The client
/// bound exceeds both, so the database reports its own cause first.
fn lookup_timeout_for(database: &DatabaseConfig) -> Duration {
    database
        .acquire_timeout
        .saturating_add(database.statement_timeout)
        .saturating_add(Duration::from_secs(1))
}

/// One token authentication is one `Db::within` operation on the write
/// pool, bounded on the client by acquire + statement timeout (the same
/// bound `Db` uses); it exceeds neither, so `FG-DB-0001` names the cause.
fn auth_timeout_for(database: &DatabaseConfig) -> Duration {
    database
        .acquire_timeout
        .saturating_add(database.statement_timeout)
}

/// A dispatched request runs one authentication and then one lookup, one
/// after the other, before its handler. The request timeout
/// (`FG-WEB-0002`) must not fire before either database bound does, or the
/// log loses the database's own cause (`FG-DB-0001` with its reason): it is
/// at least the default (30 s) and always exceeds both bounds together by
/// one second. Derived instead of refused, because the defaults (acquire
/// 3 s, statement 15 s → 18 s + 19 s) already exceed 30 s.
fn request_timeout_for(database: &DatabaseConfig) -> Duration {
    auth_timeout_for(database)
        .saturating_add(lookup_timeout_for(database))
        .saturating_add(Duration::from_secs(1))
        .max(AppConfig::default().request_timeout)
}

/// The application config `forge serve` runs with. git POSTs get
/// `git.http.timeout_ms` instead of the request timeout (they read the
/// whole request first, under their own idle and size limits).
fn app_config_for(
    database: &DatabaseConfig,
    git_http: &GitHttpConfig,
    server: &forge_core::config::ServerLimitsConfig,
) -> AppConfig {
    AppConfig {
        request_timeout: request_timeout_for(database),
        git_rpc_timeout: git_http.timeout,
        body_read_timeout: server.body_read_timeout,
        ..AppConfig::default()
    }
}

/// Token lookups run on the write pool (ADR-0018: only it can read the
/// hashes); at most half of its connections may serve them, so a flood of
/// random tokens cannot starve writers. At least one.
fn auth_permits(database: &DatabaseConfig) -> usize {
    // A u32 always fits a usize on the supported (32/64-bit) targets.
    usize::try_from(database.write_max_connections / 2)
        .unwrap_or(usize::MAX)
        .max(1)
}

/// The readiness bound must exceed what the database probe can take on its
/// own (acquire, then the ping round trip, each up to acquire_timeout), so
/// /readyz reports FG-DB-0001 with its reason instead of FG-WEB-0005.
fn probe_timeout_for(database: &DatabaseConfig) -> Duration {
    database
        .acquire_timeout
        .saturating_mul(2)
        .saturating_add(Duration::from_secs(1))
}

/// `clients.dir`, or `<directory of the forge executable>/../share/forge/clients`
/// (`/usr/local/bin/forge` → `/usr/local/share/forge/clients`).
pub(crate) fn clients_dir(cfg: &Config) -> Result<std::path::PathBuf, ForgeError> {
    if let Some(dir) = &cfg.clients.dir {
        return Ok(dir.clone());
    }
    let exe = std::env::current_exe().map_err(|e| {
        ForgeError::new(forge_errors::ErrorCode::ConfigInvalid)
            .with_context("config_key", forge_core::config::CLIENTS_DIR_KEY)
            .with_context("reason", "install_dir_unknown")
            .with_source(e)
    })?;
    let bin = exe.parent().ok_or_else(|| {
        ForgeError::new(forge_errors::ErrorCode::ConfigInvalid)
            .with_context("config_key", forge_core::config::CLIENTS_DIR_KEY)
            .with_context("reason", "install_dir_unknown")
    })?;
    Ok(bin.join("..").join("share").join("forge").join("clients"))
}

#[cfg(test)]
mod tests {
    use forge_core::config::{load, Env};

    use super::*;

    #[test]
    fn the_readiness_bound_exceeds_the_database_probe_bounds() {
        let cfg = load(
            None,
            &Env::from_pairs([("FORGE_DATABASE_ACQUIRE_TIMEOUT_MS", "4000")]),
        )
        .expect("config");
        let bound = probe_timeout_for(&cfg.database);
        assert!(bound > cfg.database.acquire_timeout * 2, "{bound:?}");
    }

    /// M4 C13: the SSH clone host comes from the configuration, else from
    /// the web origin's host and the SSH port.
    #[test]
    fn the_ssh_clone_host_follows_the_configuration_then_the_web_origin() {
        let cfg = load(
            None,
            &Env::from_pairs([("FORGE_GIT_SSH_BIND", "0.0.0.0:2200")]),
        )
        .expect("config");
        assert_eq!(
            ssh_clone_host(&cfg, "https://git.example.test:8443"),
            "git.example.test:2200"
        );
        assert_eq!(
            ssh_clone_host(&cfg, "https://git.example.test"),
            "git.example.test:2200"
        );
        assert_eq!(ssh_clone_host(&cfg, "http://[::1]:8080"), "[::1]:2200");
        let cfg = load(
            None,
            &Env::from_pairs([("FORGE_GIT_SSH_CLONE_HOST", "ssh.example.test:22")]),
        )
        .expect("config");
        assert_eq!(
            ssh_clone_host(&cfg, "https://git.example.test"),
            "ssh.example.test:22"
        );
    }

    #[test]
    fn the_lookup_bound_exceeds_acquire_plus_statement() {
        let cfg = load(None, &Env::from_pairs([])).expect("config");
        let bound = lookup_timeout_for(&cfg.database);
        assert!(
            bound > cfg.database.acquire_timeout + cfg.database.statement_timeout,
            "{bound:?}"
        );
    }

    /// The request timeout never fires before the database bounds of the
    /// authentication and the lookup of one dispatched request, for the
    /// defaults and for large statement timeouts; it never drops below
    /// the 30 s default.
    #[test]
    fn the_request_bound_exceeds_authentication_plus_lookup() {
        let configs = [
            vec![],
            vec![("FORGE_DATABASE_STATEMENT_TIMEOUT_MS", "60000")],
            vec![
                ("FORGE_DATABASE_ACQUIRE_TIMEOUT_MS", "10000"),
                ("FORGE_DATABASE_STATEMENT_TIMEOUT_MS", "120000"),
            ],
            vec![
                ("FORGE_DATABASE_ACQUIRE_TIMEOUT_MS", "100"),
                ("FORGE_DATABASE_STATEMENT_TIMEOUT_MS", "200"),
            ],
        ];
        for pairs in configs {
            let cfg = load(None, &Env::from_pairs(pairs.clone())).expect("config");
            let db = &cfg.database;
            let request = app_config_for(db, &cfg.git_http, &cfg.server.limits).request_timeout;
            let needed = auth_timeout_for(db) + lookup_timeout_for(db);
            assert!(request > needed, "{pairs:?}: {request:?} <= {needed:?}");
            assert!(
                request >= AppConfig::default().request_timeout,
                "{pairs:?}: {request:?}"
            );
            assert!(
                auth_timeout_for(db) >= db.acquire_timeout + db.statement_timeout,
                "{pairs:?}"
            );
        }
        // The defaults alone would not fit the fixed 30 s.
        let defaults = load(None, &Env::from_pairs([])).expect("config");
        assert!(
            auth_timeout_for(&defaults.database) + lookup_timeout_for(&defaults.database)
                > AppConfig::default().request_timeout
        );
    }

    #[test]
    fn authentication_may_use_at_most_half_of_the_write_pool() {
        for (write_max, permits) in [("10", 5), ("3", 1), ("1", 1), ("30", 15)] {
            let cfg = load(
                None,
                &Env::from_pairs([
                    ("FORGE_DATABASE_WRITE_MAX_CONNECTIONS", write_max),
                    ("FORGE_DATABASE_MIN_CONNECTIONS", "1"),
                ]),
            )
            .expect("config");
            assert_eq!(
                auth_permits(&cfg.database),
                permits,
                "write_max={write_max}"
            );
        }
    }

    /// `forge serve` authenticates with the real token store: a token issued
    /// in the database resolves to its owner through the state's
    /// authenticator, and an unknown one is FG-AUTH-0001.
    #[tokio::test]
    async fn serve_wires_the_database_token_authenticator() {
        use forge_core::{RequestId, Scope};
        use forge_db::change::{Actor, ChangeContext};
        use forge_db::test_support::FreshDb;
        use forge_db::tokens::{self, NewToken};
        use forge_db::users::{self, NewUser};
        use forge_errors::ErrorCode;

        let t = FreshDb::migrated().await;
        let rid = |s: &str| RequestId::parse(s).expect("request id");
        let ctx = ChangeContext::new(Actor::System, rid("req-serve-user"));
        let alice = users::create(
            &t.db,
            &ctx,
            &NewUser::human("alice", "Alice", "alice@example.test"),
        )
        .await
        .expect("user")
        .user_id;
        let new = NewToken {
            user: alice,
            name: "laptop".to_owned(),
            scopes: vec![Scope::ReadRepository],
            expires_in: None,
            is_agent: false,
        };
        let issued = tokens::issue(
            &t.db,
            &ChangeContext::new(Actor::System, rid("req-serve-tok")),
            &new,
        )
        .await
        .expect("issue");
        let cfg = load(
            None,
            &Env::from_pairs([("FORGE_DATABASE_ACQUIRE_TIMEOUT_MS", "4000")]),
        )
        .expect("config");
        let state = app_state(&t.db, &cfg.database, cfg.web.session_idle, None);
        let identity = state
            .authenticator
            .authenticate(&rid("req-serve-auth"), &issued.token.reveal())
            .await
            .expect("the issued token authenticates");
        assert_eq!(identity.user_id, alice);
        assert_eq!(identity.scopes, vec![Scope::ReadRepository]);
        let unknown =
            "fgp_00000000000000ff_ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";
        let err = state
            .authenticator
            .authenticate(&rid("req-serve-unknown"), unknown)
            .await
            .expect_err("unknown token");
        assert_eq!(err.code(), ErrorCode::Unauthenticated);
        let probes: Vec<&str> = state.probes.iter().map(|p| p.name()).collect();
        assert_eq!(probes, ["database"]);
        // M2 MR3: the session store is wired the same way.
        let session = forge_db::test_support::issue_session(&t.db, alice).await;
        let sessions = state.sessions.as_ref().expect("sessions are wired");
        let identity = sessions
            .authenticate_session(&rid("req-serve-session"), &session.token.reveal())
            .await
            .expect("the issued session authenticates");
        assert_eq!(identity.user_id, alice);
        assert_eq!(identity.session_id, session.session_id);
        t.drop_now().await;
    }
}
