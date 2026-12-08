//! `forge doctor` — read-only checks of everything `forge serve` needs:
//! configuration, database (reachable, TLS, version, read role), the
//! bootstrap guards of ADR-0018 (`db.bootstrap`), the connection budget
//! (`db.connections`), the server's NOTIFY queue (`db.notify_queue`, plan
//! 18 S2), schema, the outbox backlog and sequencer lag
//! (`outbox.unsequenced_count`, `outbox.sequencer_lag`), the audit seal
//! (`audit.seal_backlog`, `audit.seal_verify`), the job queue
//! (`jobs.dead`, `jobs.expired_leases`, `jobs.queue_depth`), the event
//! subscribers (`subscribers.lag`, `subscribers.dead_letters`), who
//! administers forge (`users.administration`), repository provisioning and
//! storage (`repositories.provisioning`, `repositories.storage`), merge
//! request mergeability (`review.mergeability`, M3 R2), service accounts
//! (`service_accounts.tokens_expiring`, `service_accounts.ownerless`, M3
//! S0), check reporters (`checks.reporters`, M3 C1), storage
//! root, the git binary, the embedded web UI (`web.ui`) and the OIDC
//! provider (`auth.oidc`, M2 MR4), the local LLM gateway (`llm.*`, plan
//! 19 §8.4: never part of `/readyz`), the AI evaluation bench
//! (`ai_eval.runner`, `ai_eval.baseline_age`, plan 17 P17-8). One line
//! per check (`--json` for scripts and the later diag bundle). Nothing is
//! created, migrated or changed: every database check runs on the read
//! pool, except `audit.seal_verify`, which reads the sealed act-as columns
//! in a SELECT-only transaction on the write pool that always rolls back.
//!
//! A check that depends on an earlier failed one is `skip`. The command
//! fails with the most severe error found (alert before warn before info),
//! so the exit code and the logged FG code name the worst problem.

use std::path::Path;

use forge_core::config::{self, Config};
use forge_core::{telemetry, RequestId};
use forge_db::{bootstrap, jobs, sequencer, Db, MIGRATOR};
use forge_errors::{ForgeError, Severity};
use forge_git::{Git, GitConfig, StorageRoot};

use crate::runtime::block_on;

// M3 O1: backup.last_success, backup.state_copy (no database).
mod backup;
// M3 C1: required checks have a reporter.
// M3 S2: the act-as keys.
mod act_as;
// Plan 17 P17-8: the AI evaluation bench (FG-AIASSET-0002).
mod ai_eval;
// Plan 16 A3: the agent part signing keys (FG-AGENT-0003).
pub(crate) mod agent;
mod checks;
// M4 C2: CI pipelines.
mod ci;
// M4 C3: CI runners (FG-CI-0005).
mod ci_runners;
// M4 C6: the CI variables' keys.
mod ci_secrets;
// M4 C11: deployment targets, pins and the deploy key.
mod deploy;
// ADR-0021 amendment 2026-12-02: the portal's members, pre-provisioned.
mod directory;
// Plan 15 MR 3: groups stored wider than their parent (info).
mod groups;
// M3 I1c: the integrations' event feed.
mod integrations;
// M3 O3: FG-GIT-0018, FG-GIT-0019, the ref count.
mod maintenance;
// M3 O2: the push mirror (FG-INT-0013, FG-INT-0014).
mod mirror;
// M3 N1: FG-INT-0015 (the mail queue and the relay).
mod notify;
// Plan 19 L5-3 / L5-11: the local LLM gateway (llm.endpoint, llm.model,
// llm.num_ctx, llm.kanflow_gate; llm.queue_age with the database).
mod llm;
mod oidc;
// ADR-0038 §1: the PFS org master's copy.
mod org;
// ADR-0036: the PFS portal's news.
mod portal;
mod render;
// ── D4 MR3b ──
mod repositories;
// M3 R2: FG-REVIEW-0003.
mod review;
// ── end D4 MR3b ──
mod seal;
// M3 S0: FG-AUTH-0019, FG-AUTH-0010 ownerless_service_account.
mod service_accounts;
// ── C5 ──
mod subscribers;
// ── end C5 ──
mod users;
// ── M3 I2 ──
mod webhooks;
// ── end M3 I2 ──

/// The outcome of one check.
enum Outcome {
    Ok(String),
    /// Passed, but not fully checked (no FG code: the exit code stays 0;
    /// `--json` reports `"status": "warn"` and `"ok": false`).
    Warn(String),
    Fail(ForgeError),
    Skip(&'static str),
}

struct Check {
    name: &'static str,
    outcome: Outcome,
}

/// The rendered report and the most severe failure, if any.
pub struct Report {
    pub text: String,
    pub failure: Option<ForgeError>,
}

/// The checks that need a connected database.
const DB_CHECKS: [&str; 53] = [
    "db.bootstrap",
    "db.connections",
    // Plan 18 S2: FG-DB-0023 (the server's NOTIFY queue).
    "db.notify_queue",
    "schema",
    "outbox.unsequenced_count",
    "outbox.sequencer_lag",
    // ── C8 ──
    "audit.seal_backlog",
    "audit.seal_verify",
    // ── end C8 ──
    // C6: the job queue.
    "jobs.dead",
    "jobs.expired_leases",
    "jobs.queue_depth",
    // ── C5 ──
    "subscribers.lag",
    "subscribers.dead_letters",
    // ── end C5 ──
    // D3 MR2: FG-AUTH-0010.
    "users.administration",
    // Plan 15 MR 3: rows stored wider than the group above (info).
    groups::NAME,
    // ── D4 MR3b: FG-REPO-0012, FG-REPO-0002 ──
    "repositories.provisioning",
    "repositories.storage",
    // ── end D4 MR3b ──
    // M3 R2: FG-REVIEW-0003.
    "review.mergeability",
    // M3 R4: FG-REVIEW-0009 (the reconciliation keeps up).
    "review.merges",
    // M4 C8: FG-CI-0024 (the merge queue's worker keeps up).
    "review.merge_queue",
    // M4 close: the instance's merge.allow_full_auto (FG-REVIEW-0032).
    review::AUTO_MERGE,
    // M3 S0: FG-AUTH-0019 (rotate before expiry), FG-AUTH-0010 (an owner).
    "service_accounts.tokens_expiring",
    "service_accounts.ownerless",
    // M3 C1: every required check namespace has a reporter (warn).
    "checks.reporters",
    // Check run retention: due runs left past the window (warn).
    "checks.retention",
    // M3 I1c: FG-INT-0009, the feed's bound, retention.
    integrations::NAMES[0],
    integrations::NAMES[1],
    integrations::NAMES[2],
    // M3 O3: the repository maintenance ledger.
    "repositories.maintenance",
    "repositories.integrity",
    "repositories.refs",
    // M3 O3 review: FG-GIT-0020 (a packed-refs.lock nobody holds).
    "repositories.stale_locks",
    // M3 S2: FG-SYS-0002 (the act-as keys).
    act_as::NAME,
    // M3 I2: FG-INT-0004 / FG-INT-0011 in the last 24 hours.
    webhooks::DELIVERIES,
    // M3 N1: FG-INT-0015 (the mail queue, the relay).
    notify::NAMES[0],
    notify::NAMES[1],
    // M3 O2: the push mirror's settings, failures (FG-INT-0013) and lag
    // (FG-INT-0014).
    mirror::NAMES[0],
    mirror::NAMES[1],
    mirror::NAMES[2],
    // M4 C2: FG-CI-0002 (unanswered pushes), stale pipelines.
    ci::NAME,
    // M4 C3: FG-CI-0005 (jobs waiting without a runner).
    ci_runners::NAME,
    // M4 C6: FG-CI-0016 (the CI variables' keys).
    ci_secrets::NAME,
    // M4 C11: FG-DEPLOY-0008 / 0004 (the deploy key, the pinned host keys).
    deploy::NAME,
    // ADR-0036: FG-INT-0023 / 0022 (the portal's news: given up, waiting).
    portal::NEWS,
    // ADR-0038 §1: FG-INT-0028 (the org master's copy is stale).
    org::NAME,
    // Plan 16 A3: FG-AGENT-0003 (the agent part signing keys).
    agent::NAME,
    // Plan 16 §8 (A12): revoked part versions still in a tip's lock (warn).
    agent::REVOKED_IN_USE,
    // Plan 16 §11.5 P4: whether community parts are forbidden (FG-AGENT-0026).
    agent::COMMUNITY_POLICY,
    // Plan 19 L5-11: FG-LLM-0004 (a request queued past its deadline).
    llm::QUEUE_AGE,
    // Plan 22 stage 1: the AI merge risk layer's response rate (24 h).
    llm::MERGE_RISK,
    // Plan 23: the content translation's backlog and budget.
    llm::TRANSLATE,
    // Plan 17 P17-8: FG-AIASSET-0002 (no live gpu-eval runner for a waiting
    // bench job; no passing nightly bench in 48 h).
    ai_eval::RUNNER,
    ai_eval::BASELINE_AGE,
];

/// Every failed check is logged once here (with `request_id`); the caller
/// prints the worst one without logging it again.
pub fn run(
    config_file: Option<&Path>,
    as_json: bool,
    request_id: &RequestId,
) -> Result<Report, ForgeError> {
    let checks = block_on(async { Ok(collect(config_file).await) })?;
    for c in &checks {
        if let Outcome::Fail(e) = &c.outcome {
            telemetry::log_failure(e, request_id);
        }
    }
    let text = if as_json {
        render::json(&checks)
    } else {
        render::text(&checks)
    };
    Ok(Report {
        text,
        failure: most_severe(checks),
    })
}

/// `forge doctor --json`'s report for `forge diagnose` (plan 19 L5-7): a
/// fact of the diagnosis, so its failures are not logged here (the report
/// carries them).
pub(crate) async fn json_report(config_file: Option<&Path>) -> String {
    render::json(&collect(config_file).await)
}

async fn collect(config_file: Option<&Path>) -> Vec<Check> {
    let mut checks = Vec::new();
    let cfg = config::Env::from_process().and_then(|env| config::load(config_file, &env));
    let cfg: Option<Config> = match cfg {
        Ok(cfg) => {
            checks.push(ok("config", "loaded"));
            Some(cfg)
        }
        Err(e) => {
            checks.push(fail("config", e));
            None
        }
    };
    let Some(cfg) = cfg else {
        for name in ["database"].into_iter().chain(DB_CHECKS).chain(["storage"]) {
            checks.push(skip(name, "configuration invalid"));
        }
        checks.push(git_check().await);
        checks.push(web_ui_check());
        checks.push(skip("auth.oidc", "configuration invalid"));
        for name in llm::NAMES {
            checks.push(skip(name, "configuration invalid"));
        }
        for name in backup::NAMES {
            checks.push(skip(name, "configuration invalid"));
        }
        return checks;
    };

    // Opened first: `repositories.storage` (a database check) needs it.
    let storage = cfg.storage_root().and_then(StorageRoot::open);
    match Db::connect(&cfg.database).await {
        Ok(db) => {
            checks.push(ok("database", db.target()));
            checks.extend(database_checks(&db, &cfg, storage.as_ref().ok()).await);
            db.close().await;
        }
        Err(e) => {
            checks.push(fail("database", e));
            for name in DB_CHECKS {
                checks.push(skip(name, "database unavailable"));
            }
        }
    }

    checks.push(match storage {
        Ok(opened) => ok("storage", &opened.path().display().to_string()),
        Err(e) => fail("storage", e),
    });
    checks.push(git_check().await);
    checks.push(web_ui_check());
    // M2 MR4: the sign-in's provider (needs no database).
    checks.push(oidc::oidc_check(&cfg).await);
    // Plan 19 L5-3 / L5-11: the local LLM gateway (no database).
    checks.extend(llm::gateway_checks(&cfg).await);
    // M3 I2: the webhook settings (no database).
    checks.extend(webhooks::config_checks(&cfg));
    // M3 O1: the backups (no database).
    checks.extend(backup::backup_checks(&cfg.backup));
    checks
}

/// `web.ui` (ADR-0022 §2): a binary built without `embed-ui` serves the
/// placeholder shell — the API works, the browser UI does not. Not a
/// failure (development and tests run so), but never silent.
fn web_ui_check() -> Check {
    match forge_web::ui::status() {
        forge_web::UiStatus::Placeholder => warn(
            "web.ui",
            "placeholder (built without the embed-ui feature: no web UI is served; \
             release builds use --features embed-ui)",
        ),
        forge_web::UiStatus::Embedded { index_sha256 } => ok(
            "web.ui",
            &format!("embedded (index.html sha256 {index_sha256})"),
        ),
    }
}

async fn database_checks(db: &Db, cfg: &Config, root: Option<&StorageRoot>) -> Vec<Check> {
    let bootstrap = match bootstrap::check(db, &cfg.database.privileged_members).await {
        Ok(version) => ok("db.bootstrap", &format!("version {version}, guards intact")),
        Err(e) => fail("db.bootstrap", e),
    };
    let connections = match bootstrap::check_connections(db, &cfg.database).await {
        Ok(b) => ok(
            "db.connections",
            &format!("{} needed of {} usable", b.needed, b.usable),
        ),
        Err(e) => fail("db.connections", e),
    };
    let notify_queue = notify_queue_check(db).await;
    let schema = match forge_db::status(db, &MIGRATOR).await {
        Ok(st) => match st.incompatibility() {
            None => ok(
                "schema",
                &format!("compatible ({} applied)", st.applied.len()),
            ),
            Some(e) => fail("schema", e.with_context("target", db.target())),
        },
        Err(e) => fail("schema", e),
    };
    let [unsequenced, lag] = outbox_checks(db).await;
    // ── C8 ──
    let [seal_backlog, seal_verify] = seal::seal_checks(db, cfg).await;
    // ── end C8 ──
    let [dead, leases, depth] = job_checks(db).await;
    // ── C5 ──
    let [subscriber_lag, dead_letters] = subscribers::subscriber_checks(db).await;
    // ── end C5 ──
    let administration = users::administration_check(db).await;
    let group_visibility = groups::visibility_check(db).await;
    // ── D4 MR3b ──
    let [provisioning, storage] =
        repositories::repository_checks(db, root, forge_db::repositories::PROVISIONING_STUCK_AFTER)
            .await;
    // ── end D4 MR3b ──
    let mergeability = review::mergeability_check(db).await;
    let merges = review::merges_check(db).await;
    let merge_queue = review::merge_queue_check(db).await;
    let auto_merge = review::auto_merge_check(db).await;
    let [sa_expiring, sa_ownerless] = service_accounts::service_account_checks(db).await;
    let reporters = checks::reporters_check(db).await;
    let check_retention = checks::retention_check(db, cfg.review.check_run_retention_days).await;
    let [feed_lag, watermark, retention] = integrations::feed_checks(db).await;
    let [maintained, integrity, refs] = maintenance::maintenance_checks(db, &cfg.maintenance).await;
    let stale_locks = maintenance::stale_locks_check(db, root).await;
    let act_as_keys = act_as::keys_check(db, cfg).await;
    let webhook_deliveries = webhooks::deliveries_check(db, &cfg.webhook).await;
    let [mail_queue, mail_relay] = notify::notify_checks(db, &cfg.notify).await;
    let [mirror_config, mirror_status, mirror_lag] = mirror::mirror_checks(db, &cfg.mirror).await;
    let pipelines = ci::pipelines_check(db).await;
    let runners = ci_runners::runners_check(db).await;
    let secret_keys = ci_secrets::secret_keys_check(db, cfg).await;
    let known_hosts = deploy::known_hosts_check(db, cfg).await;
    let portal_news = portal::news_check(db, cfg).await;
    let org_claims = oidc::org_claims_check(db, cfg).await;
    let admin_role = oidc::admin_role_check(db, cfg).await;
    let org_master = org::master_check(db, cfg).await;
    let auth_directory = directory::directory_check(db, cfg).await;
    let agent_keys = agent::signing_keys_check(db, cfg).await;
    let agent_revoked = agent::revoked_in_use_check(db, cfg, root).await;
    let agent_community = agent::community_policy_check(db).await;
    let llm_queue = llm::queue_check(db, &cfg.llm).await;
    let llm_merge_risk = llm::merge_risk_check(db, &cfg.llm).await;
    let llm_translate = llm::translate_check(db, cfg).await;
    let ai_eval_runner = ai_eval::runner_check(db).await;
    let ai_eval_baseline = ai_eval::baseline_check(db).await;
    vec![
        bootstrap,
        connections,
        notify_queue,
        schema,
        unsequenced,
        lag,
        seal_backlog,
        seal_verify,
        dead,
        leases,
        depth,
        subscriber_lag,
        dead_letters,
        administration,
        group_visibility,
        provisioning,
        storage,
        mergeability,
        merges,
        merge_queue,
        auto_merge,
        sa_expiring,
        sa_ownerless,
        reporters,
        check_retention,
        feed_lag,
        watermark,
        retention,
        integrations::sink_compare_check(cfg),
        maintained,
        integrity,
        refs,
        stale_locks,
        act_as_keys,
        webhook_deliveries,
        mail_queue,
        mail_relay,
        mirror_config,
        mirror_status,
        mirror_lag,
        pipelines,
        runners,
        secret_keys,
        known_hosts,
        portal_news,
        org_claims,
        admin_role,
        org_master,
        auth_directory,
        agent_keys,
        agent_revoked,
        agent_community,
        llm_queue,
        llm_merge_risk,
        llm_translate,
        ai_eval_runner,
        ai_eval_baseline,
    ]
}

/// `db.notify_queue` (`FG-DB-0023`, plan 18 S2): how full the server's
/// NOTIFY queue is. It fills while a session that LISTENs stays in a
/// transaction; full, every transaction that notifies fails at its commit.
async fn notify_queue_check(db: &Db) -> Check {
    const NAME: &str = "db.notify_queue";
    let usage = match forge_db::wake::notify_queue_usage(db).await {
        Ok(usage) => usage,
        Err(e) => return fail(NAME, e),
    };
    match forge_db::wake::check_notify_queue(usage) {
        Ok(()) => ok(NAME, &format!("{:.1} % used", usage * 100.0)),
        Err(e) => fail(NAME, e),
    }
}

// ── C6: the job queue ────────────────────────────────────────────────────
/// `jobs.dead` (`FG-DB-0006`), `jobs.expired_leases` and `jobs.queue_depth`
/// (`FG-DB-0017`), ADR-0016 §7.
async fn job_checks(db: &Db) -> [Check; 3] {
    const NAMES: [&str; 3] = ["jobs.dead", "jobs.expired_leases", "jobs.queue_depth"];
    let h = match jobs::health(db).await {
        Ok(Some(h)) => h,
        Ok(None) => return NAMES.map(|n| skip(n, "schema not migrated")),
        Err(e) => {
            return [
                fail(NAMES[0], e),
                skip(NAMES[1], "job health unavailable"),
                skip(NAMES[2], "job health unavailable"),
            ]
        }
    };
    let dead = match h.check_dead() {
        Ok(()) => ok(
            NAMES[0],
            &format!(
                "none in the last 24 h ({} in total)",
                sequencer::shown(h.dead_total)
            ),
        ),
        Err(e) => fail(NAMES[0], e),
    };
    let leases = match h.check_expired_leases() {
        Ok(()) => ok(NAMES[1], "none unreaped"),
        Err(e) => fail(NAMES[1], e),
    };
    let depth = match h.check_queue_depth() {
        Ok(()) => ok(NAMES[2], &depth_detail(&h.depth)),
        Err(e) => fail(NAMES[2], e),
    };
    [dead, leases, depth]
}

fn depth_detail(depth: &[jobs::KindDepth]) -> String {
    if depth.is_empty() {
        return "no ready jobs".to_owned();
    }
    depth
        .iter()
        .map(|k| format!("{} {}", k.kind, sequencer::shown(k.ready)))
        .collect::<Vec<_>>()
        .join(", ")
}
// ── end C6 ───────────────────────────────────────────────────────────────

/// `outbox.unsequenced_count` (what waits for a number) and
/// `outbox.sequencer_lag` (`FG-DB-0005`, ADR-0016 §7).
async fn outbox_checks(db: &Db) -> [Check; 2] {
    match sequencer::backlog(db).await {
        Ok(Some(b)) => {
            let audit = b.unsequenced_audit.map_or_else(
                || "audit sequencing off".to_owned(),
                |n| format!("{} audit", sequencer::shown(n)),
            );
            let count = ok(
                "outbox.unsequenced_count",
                &format!("{} events, {audit}", sequencer::shown(b.unsequenced_events)),
            );
            let lag = match b.check_lag() {
                Ok(()) => ok("outbox.sequencer_lag", &lag_ok_detail(&b)),
                Err(e) => fail("outbox.sequencer_lag", e),
            };
            [count, lag]
        }
        Ok(None) => [
            skip("outbox.unsequenced_count", "schema not migrated"),
            skip("outbox.sequencer_lag", "schema not migrated"),
        ],
        Err(e) => [
            fail("outbox.unsequenced_count", e),
            skip("outbox.sequencer_lag", "backlog unavailable"),
        ],
    }
}

/// The ok detail of `outbox.sequencer_lag`. Without a backlog a stale or
/// missing heartbeat is not lag, but it is not a running worker either: say
/// so, so an operator does not read "ok" as "the worker runs".
fn lag_ok_detail(b: &sequencer::Backlog) -> String {
    match (b.heartbeat_stale(), b.heartbeat_age_ms) {
        (false, Some(age)) => format!("heartbeat {age} ms ago"),
        (true, Some(age)) => format!("no backlog, worker not observed (heartbeat {age} ms ago)"),
        (_, None) => "no backlog, worker not observed (no heartbeat yet)".to_owned(),
    }
}

/// `git version` from PATH, with an isolated HOME (no user configuration).
async fn git_check() -> Check {
    let git = Git::new(GitConfig::new("git", std::env::temp_dir()));
    match forge_git::version::detect(&git).await {
        Ok(v) => ok("git", &format!("git {v}")),
        Err(e) => fail("git", e),
    }
}

fn ok(name: &'static str, detail: &str) -> Check {
    Check {
        name,
        outcome: Outcome::Ok(detail.to_owned()),
    }
}

fn warn(name: &'static str, detail: &str) -> Check {
    Check {
        name,
        outcome: Outcome::Warn(detail.to_owned()),
    }
}

fn fail(name: &'static str, e: ForgeError) -> Check {
    Check {
        name,
        outcome: Outcome::Fail(e),
    }
}

fn skip(name: &'static str, why: &'static str) -> Check {
    Check {
        name,
        outcome: Outcome::Skip(why),
    }
}

fn rank(severity: Severity) -> u8 {
    match severity {
        Severity::Alert => 3,
        Severity::Warn => 2,
        Severity::Info => 1,
    }
}

fn most_severe(checks: Vec<Check>) -> Option<ForgeError> {
    checks
        .into_iter()
        .filter_map(|c| match c.outcome {
            Outcome::Fail(e) => Some(e),
            Outcome::Ok(_) | Outcome::Warn(_) | Outcome::Skip(_) => None,
        })
        // The first of the most severe: earlier checks are more fundamental.
        .rev()
        .max_by_key(|e| rank(e.code().severity()))
}

#[cfg(test)]
mod tests {
    use forge_errors::ErrorCode;

    use super::*;

    #[test]
    fn the_most_severe_failure_wins_and_ties_go_to_the_earlier_check() {
        let checks = vec![
            ok("config", "loaded"),
            fail("database", ForgeError::new(ErrorCode::DbUnavailable)),
            fail("storage", ForgeError::new(ErrorCode::StorageMissing)),
            fail("git", ForgeError::new(ErrorCode::GitUnavailable)),
        ];
        let worst = most_severe(checks).expect("a failure");
        assert_eq!(worst.code(), ErrorCode::DbUnavailable);
    }

    fn backlog(age: Option<i64>) -> sequencer::Backlog {
        sequencer::Backlog {
            unsequenced_events: 0,
            unsequenced_audit: None,
            heartbeat_age_ms: age,
            lock_holder_pid: None,
        }
    }

    #[test]
    fn an_idle_lag_check_says_when_the_worker_is_not_observed() {
        assert_eq!(lag_ok_detail(&backlog(Some(1200))), "heartbeat 1200 ms ago");
        assert_eq!(
            lag_ok_detail(&backlog(Some(90_000))),
            "no backlog, worker not observed (heartbeat 90000 ms ago)"
        );
        assert_eq!(
            lag_ok_detail(&backlog(None)),
            "no backlog, worker not observed (no heartbeat yet)"
        );
    }
}
