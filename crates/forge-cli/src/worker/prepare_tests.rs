//! The prepare job end to end (plan 18 S6, ADR-0037 (f)): the production
//! handlers and subscribers against a migrated database and real git. A
//! version is prepared by one job that writes what the four jobs wrote; a
//! failed step is handed over to its own job only; the merge request
//! pipeline is asked for only when the merged tree has a `.forge-ci.yml`.

use forge_core::MergeabilityStatus;
use forge_db::jobs::Ran;
use forge_review::StoredMergeRequest;

use crate::worker::review::mergeability_tests::{commit_on, oid, World};

/// The (name, status, conclusion) of forge's runs on `head`, by name.
async fn runs(w: &World, head: &str) -> Vec<(String, String, Option<String>)> {
    let mut runs: Vec<(String, String, Option<String>)> =
        forge_db::checks::check_runs(&w.t.db, w.project, &oid(head))
            .await
            .expect("runs")
            .iter()
            .filter(|r| r.reported_by.is_none())
            .map(|r| {
                (
                    r.name.as_str().to_owned(),
                    format!("{:?}", r.status),
                    r.conclusion.map(|c| format!("{c:?}")),
                )
            })
            .collect();
    runs.sort();
    runs
}

/// The kinds of the jobs about `mr` (by merge request id) or its `head`
/// (the head-keyed checks), sorted.
async fn kinds(w: &World, mr: &StoredMergeRequest, head: &str) -> Vec<String> {
    let rows =
        w.t.json_rows(&format!(
            "SELECT kind FROM forge.jobs WHERE payload ->> 'merge_request_id' = '{}' \
             OR payload ->> 'head_sha' = '{head}' ORDER BY kind",
            mr.id.get()
        ))
        .await;
    rows.iter()
        .filter_map(|r| r["kind"].as_str().map(str::to_owned))
        .collect()
}

/// `main` with a README (its commit).
async fn main(w: &mut World) -> String {
    let base = commit_on(
        &w.path,
        None,
        &[(
            "README", "base
",
        )],
    );
    w.push("main", Some(&base)).await;
    base
}

/// A branch `source` one commit ahead of `base`, adding `files`.
async fn branch(w: &mut World, base: &str, source: &str, files: &[(&str, &str)]) -> String {
    let mut all = vec![(
        "README", "base
",
    )];
    all.extend_from_slice(files);
    let head = commit_on(&w.path, Some(base), &all);
    w.push(source, Some(&head)).await;
    head
}

/// One version: one prepare job, and none of the four it replaces; it
/// writes forge's runs and the mergeability decision, and its version
/// event says `prepared`. It writes what the four jobs write for the same
/// change (the version job of a job enqueued before S6 still runs the old
/// way, which is the comparison).
#[tokio::test]
async fn prepare_writes_the_same_check_runs_as_the_four_jobs() {
    let mut w = World::new().await;
    let base = main(&mut w).await;
    let one = branch(
        &mut w,
        &base,
        "one",
        &[(".env", "A=1\n"), ("notes.md", "# One\n")],
    )
    .await;
    let two = branch(
        &mut w,
        &base,
        "two",
        &[(".env", "A=2\n"), ("notes.md", "# Two\n")],
    )
    .await;
    let prepared = w.open("one", "main").await;
    w.drain().await;
    let legacy = w.open("two", "main").await;
    // As if enqueued before S6: the version job, not the prepare job.
    w.t.exec_superuser(&format!(
        "UPDATE forge.jobs SET kind = 'merge_request.refresh', \
         dedup_key = replace(dedup_key, 'mr_prepare:', 'mr_refresh:') \
         WHERE kind = 'merge_request.prepare' AND payload ->> 'merge_request_id' = '{}'",
        legacy.id.get()
    ))
    .await;
    w.drain().await;

    let (mine, theirs) = (runs(&w, &one).await, runs(&w, &two).await);
    assert!(
        mine.iter()
            .any(|(name, _, _)| name == forge_core::checks::RISK_CHECK),
        "{mine:?}"
    );
    assert!(
        mine.iter()
            .any(|(name, _, _)| name == forge_core::checks::SPEC_LINT_CHECK),
        "{mine:?}"
    );
    assert_eq!(mine, theirs, "the same runs and answers");
    assert_eq!(
        w.status(&prepared).await.status,
        MergeabilityStatus::CanBeMerged
    );
    assert_eq!(
        w.status(&legacy).await.status,
        w.status(&prepared).await.status
    );

    let jobs = kinds(&w, &prepared, &one).await;
    for gone in [
        "merge_request.refresh",
        "merge_request.mergeability",
        "check.risk",
        "check.spec_index",
    ] {
        assert!(!jobs.iter().any(|k| k == gone), "{gone}: {jobs:?}");
    }
    assert_eq!(
        jobs.iter()
            .filter(|k| *k == "merge_request.prepare")
            .count(),
        1,
        "{jobs:?}"
    );
    let old = kinds(&w, &legacy, &two).await;
    for kind in [
        "merge_request.refresh",
        "merge_request.mergeability",
        "check.risk",
        "check.spec_index",
    ] {
        assert!(old.iter().any(|k| k == kind), "{kind}: {old:?}");
    }
    let events =
        w.t.json_rows(&format!(
            "SELECT payload FROM forge.events WHERE event_type = 'merge_request.pushed' \
             AND aggregate_id = {} ",
            prepared.id.get()
        ))
        .await;
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["payload"]["prepared"], true);
    w.t.drop_now().await;
}

/// A risk step that fails is handed over to its own `check.risk` job; the
/// prepare job still succeeds on its first attempt, the other steps are
/// done, and the risk job alone writes `forge/risk` once it can.
#[tokio::test]
async fn a_failed_risk_step_retries_only_risk() {
    let mut w = World::new().await;
    let base = main(&mut w).await;
    let head = branch(&mut w, &base, "feature", &[("notes.md", "# Notes\n")]).await;
    let mr = w.open("feature", "main").await;
    w.t.exec_superuser(
        "CREATE FUNCTION forge.s6_refuse_risk() RETURNS trigger LANGUAGE plpgsql AS $$ \
         BEGIN IF NEW.name = 'forge/risk' THEN RAISE EXCEPTION 'synthetic s6 failure'; \
         END IF; RETURN NEW; END $$",
    )
    .await;
    w.t.exec_superuser(
        "CREATE TRIGGER s6_refuse_risk BEFORE INSERT OR UPDATE ON forge.check_runs \
         FOR EACH ROW EXECUTE FUNCTION forge.s6_refuse_risk()",
    )
    .await;
    let ran = w.runner.run_once().await.expect("runner").expect("ran");
    assert!(matches!(ran, Ran::Succeeded(_)), "{ran:?}");
    let attempts = w
        .t
        .json_rows("SELECT attempts, state FROM forge.jobs WHERE kind = 'merge_request.prepare'")
        .await;
    assert_eq!(attempts.len(), 1, "{attempts:?}");
    assert_eq!(attempts[0]["attempts"], 1, "{attempts:?}");
    assert_eq!(attempts[0]["state"], "succeeded");
    let jobs = kinds(&w, &mr, &head).await;
    assert_eq!(
        jobs.iter().filter(|k| *k == "check.risk").count(),
        1,
        "handed over: {jobs:?}"
    );
    assert!(!jobs.iter().any(|k| k == "check.spec_index"), "{jobs:?}");
    let before = runs(&w, &head).await;
    assert!(
        !before
            .iter()
            .any(|(name, _, _)| name == forge_core::checks::RISK_CHECK),
        "{before:?}"
    );
    assert!(
        before
            .iter()
            .any(|(name, _, _)| name == forge_core::checks::SPEC_LINT_CHECK),
        "the spec step went on: {before:?}"
    );
    assert_eq!(w.status(&mr).await.status, MergeabilityStatus::CanBeMerged);
    w.t.exec_superuser("DROP TRIGGER s6_refuse_risk ON forge.check_runs")
        .await;
    w.drain().await;
    let after = runs(&w, &head).await;
    assert!(
        after
            .iter()
            .any(|(name, _, _)| name == forge_core::checks::RISK_CHECK),
        "the risk job wrote it: {after:?}"
    );
    let prepares =
        w.t.json_rows("SELECT count(*) AS n FROM forge.jobs WHERE kind = 'merge_request.prepare'")
            .await;
    assert_eq!(prepares[0]["n"], 1, "the prepare job did not run again");
    w.t.drop_now().await;
}

/// The merge request pipeline: a document change whose merged tree has no
/// `.forge-ci.yml` gets no `ci.pipeline_create` job; a change with one gets
/// exactly one.
#[tokio::test]
async fn a_doc_mr_without_forge_ci_yml_gets_no_pipeline_job() {
    let mut w = World::new().await;
    let base = main(&mut w).await;
    let _doc = branch(&mut w, &base, "doc", &[("notes.md", "# Notes\n")]).await;
    let _ci = branch(
        &mut w,
        &base,
        "ci",
        &[(".forge-ci.yml", "version: 1\nstages: [build]\njobs: {}\n")],
    )
    .await;
    let doc = w.open("doc", "main").await;
    let ran = w.runner.run_once().await.expect("runner").expect("ran");
    assert!(matches!(ran, Ran::Succeeded(_)), "{ran:?}");
    let ci = w.open("ci", "main").await;
    let ran = w.runner.run_once().await.expect("runner").expect("ran");
    assert!(matches!(ran, Ran::Succeeded(_)), "{ran:?}");
    let pipelines = |mr: &StoredMergeRequest| {
        format!(
            "SELECT count(*) AS n FROM forge.jobs WHERE kind = 'ci.pipeline_create' \
             AND payload ->> 'merge_request_id' = '{}'",
            mr.id.get()
        )
    };
    let none = w.t.json_rows(&pipelines(&doc)).await;
    assert_eq!(none[0]["n"], 0, "no definition, no job");
    assert_eq!(w.status(&doc).await.status, MergeabilityStatus::CanBeMerged);
    let one = w.t.json_rows(&pipelines(&ci)).await;
    assert_eq!(one[0]["n"], 1, "a definition, one job");
    w.t.drop_now().await;
}

/// A trigger refusing writes of `table` rows matching `when` (on `NEW`).
async fn refuse(w: &World, name: &str, table: &str, when: &str) {
    w.t.exec_superuser(&format!(
        "CREATE FUNCTION forge.{name}() RETURNS trigger LANGUAGE plpgsql AS $$ \
         BEGIN IF {when} THEN RAISE EXCEPTION 'synthetic s6 failure'; \
         END IF; RETURN NEW; END $$"
    ))
    .await;
    w.t.exec_superuser(&format!(
        "CREATE TRIGGER {name} BEFORE INSERT OR UPDATE ON {table} \
         FOR EACH ROW EXECUTE FUNCTION forge.{name}()"
    ))
    .await;
}

async fn allow(w: &World, name: &str, table: &str) {
    w.t.exec_superuser(&format!("DROP TRIGGER {name} ON {table}"))
        .await;
}

fn has(runs: &[(String, String, Option<String>)], name: &str) -> bool {
    runs.iter().any(|(n, _, _)| n == name)
}

/// The mergeability step fails (its result cannot be stored): the waiting
/// mergeability job is woken (ready now) and the prepare job still
/// succeeds with the other steps done; that job alone then decides.
#[tokio::test]
async fn a_failed_mergeability_step_wakes_its_own_job() {
    let mut w = World::new().await;
    let base = main(&mut w).await;
    let head = branch(&mut w, &base, "feature", &[("notes.md", "# Notes\n")]).await;
    let mr = w.open("feature", "main").await;
    refuse(
        &w,
        "s6_refuse_decision",
        "forge.merge_request_mergeability",
        "NEW.status = 'can_be_merged'",
    )
    .await;
    let ran = w.runner.run_once().await.expect("runner").expect("ran");
    assert!(matches!(ran, Ran::Succeeded(_)), "{ran:?}");
    let woken =
        w.t.json_rows(&format!(
            "SELECT run_after <= now() AS ready FROM forge.jobs \
             WHERE kind = 'merge_request.mergeability' AND state = 'queued' \
             AND payload ->> 'merge_request_id' = '{}'",
            mr.id.get()
        ))
        .await;
    assert_eq!(woken.len(), 1, "{woken:?}");
    assert_eq!(woken[0]["ready"], true, "woken, not waiting");
    let runs_now = runs(&w, &head).await;
    assert!(
        has(&runs_now, forge_core::checks::RISK_CHECK),
        "{runs_now:?}"
    );
    allow(&w, "s6_refuse_decision", "forge.merge_request_mergeability").await;
    w.drain().await;
    assert_eq!(w.status(&mr).await.status, MergeabilityStatus::CanBeMerged);
    w.t.drop_now().await;
}

/// A failed spec step is handed over to its own `check.spec_index` job
/// only; risk is done.
#[tokio::test]
async fn a_failed_spec_step_is_handed_over_to_its_own_job() {
    let mut w = World::new().await;
    let base = main(&mut w).await;
    let head = branch(&mut w, &base, "feature", &[("notes.md", "# Notes\n")]).await;
    let mr = w.open("feature", "main").await;
    refuse(
        &w,
        "s6_refuse_spec",
        "forge.check_runs",
        "NEW.name = 'forge/spec-lint'",
    )
    .await;
    let ran = w.runner.run_once().await.expect("runner").expect("ran");
    assert!(matches!(ran, Ran::Succeeded(_)), "{ran:?}");
    let jobs = kinds(&w, &mr, &head).await;
    assert_eq!(
        jobs.iter().filter(|k| *k == "check.spec_index").count(),
        1,
        "{jobs:?}"
    );
    assert!(!jobs.iter().any(|k| k == "check.risk"), "{jobs:?}");
    allow(&w, "s6_refuse_spec", "forge.check_runs").await;
    w.drain().await;
    let after = runs(&w, &head).await;
    assert!(
        has(&after, forge_core::checks::SPEC_LINT_CHECK),
        "{after:?}"
    );
    w.t.drop_now().await;
}

/// A failed risk step whose job key is held by a finished job (the head
/// was evaluated before under that key, nothing will run) is answered
/// `error` at once: never left without an answer.
#[tokio::test]
async fn a_hand_over_held_by_a_finished_job_answers_error() {
    let mut w = World::new().await;
    let base = main(&mut w).await;
    let head = branch(&mut w, &base, "feature", &[("notes.md", "# Notes\n")]).await;
    let mr = w.open("feature", "main").await;
    w.t.exec_superuser(&format!(
        "INSERT INTO forge.jobs (kind, payload, state, max_attempts, timeout_ms, dedup_key, \
         origin_request_id, finished_at) VALUES ('check.risk', '{{}}'::jsonb, 'succeeded', 5, \
         90000, 'risk:{p}:{head}:mr{mr}', 'req-old', now())",
        p = w.project.get(),
        mr = mr.id.get(),
    ))
    .await;
    refuse(
        &w,
        "s6_refuse_risk_answer",
        "forge.check_runs",
        "NEW.name = 'forge/risk' AND NEW.conclusion IS DISTINCT FROM 'error'",
    )
    .await;
    let ran = w.runner.run_once().await.expect("runner").expect("ran");
    assert!(matches!(ran, Ran::Succeeded(_)), "{ran:?}");
    let answered = forge_db::checks::check_runs(&w.t.db, w.project, &oid(&head))
        .await
        .expect("runs");
    let risk = answered
        .iter()
        .find(|r| r.name.as_str() == forge_core::checks::RISK_CHECK)
        .expect("forge/risk answered");
    assert_eq!(risk.conclusion, Some(forge_core::CheckConclusion::Error));
    allow(&w, "s6_refuse_risk_answer", "forge.check_runs").await;
    w.t.drop_now().await;
}

/// The version step decides the job's fate: a database failure while
/// recording the version is retried; a malformed payload is dead at once.
#[tokio::test]
async fn a_failed_refresh_step_is_retried_and_a_malformed_payload_is_dead() {
    let mut w = World::new().await;
    let base = main(&mut w).await;
    let _head = branch(&mut w, &base, "feature", &[("notes.md", "# Notes\n")]).await;
    let _mr = w.open("feature", "main").await;
    refuse(
        &w,
        "s6_refuse_version",
        "forge.merge_request_versions",
        "true",
    )
    .await;
    let ran = w.runner.run_once().await.expect("runner").expect("ran");
    assert!(matches!(ran, Ran::Retrying { .. }), "{ran:?}");
    allow(&w, "s6_refuse_version", "forge.merge_request_versions").await;
    w.t.exec_superuser(
        "INSERT INTO forge.jobs (kind, payload, state, max_attempts, timeout_ms, \
         origin_request_id) VALUES ('merge_request.prepare', '{\"merge_request_id\": 0}'::jsonb, \
         'queued', 5, 420000, 'req-bad')",
    )
    .await;
    let ran = w.runner.run_once().await.expect("runner").expect("ran");
    assert!(matches!(ran, Ran::Dead { .. }), "{ran:?}");
    w.t.drop_now().await;
}

/// Review of S6 (HIGH): a prepare job that dies after recording its
/// version leaves the head's checks to no one (the version says
/// `prepared`); the `prepare_sweep` answers them `error` once.
#[tokio::test]
async fn a_dead_prepare_job_after_its_version_gets_its_checks_answered() {
    let mut w = World::new().await;
    let base = main(&mut w).await;
    let head = branch(&mut w, &base, "feature", &[("notes.md", "# Notes\n")]).await;
    let mr = w.open("feature", "main").await;
    // The version step ran; then the job died (its worker was killed).
    let refs = forge_review::VersionRefs::new(
        w.storage.git.clone(),  // clone: the refs own their handles
        w.storage.root.clone(), // clone: as git
    );
    let report = forge_review::refresh_prepared(
        &w.t.db,
        &refs,
        forge_db::review::RefreshRequest {
            merge_request: mr.id,
            pushed_by: None,
        },
        false,
        &forge_core::RequestId::parse("req-died").expect("id"),
    )
    .await
    .expect("version");
    assert_eq!(report.outcome, "added");
    // ADR-0037 Amendment 2026-11-29 d: the snapshot handed to the later
    // steps answers the branches only — the sync wrote the hidden refs.
    let snapshot = report.snapshot.as_ref().expect("a snapshot");
    let hidden =
        forge_core::RefName::parse(&format!("refs/merge-requests/{}", mr.iid)).expect("ref");
    let hidden_head = forge_git::hidden_refs::merge_request_head_ref(mr.iid).expect("ref");
    assert_eq!(snapshot.below(&hidden), None);
    assert_eq!(snapshot.tip(&hidden_head), None);
    let main_ref = forge_core::RefName::parse("refs/heads/main").expect("ref");
    assert_eq!(snapshot.object(&main_ref), Some(Some(oid(&base))));
    w.t.exec_superuser(
        "UPDATE forge.jobs SET state = 'dead', finished_at = now(), \
         last_error_code = 'FG-DB-0007' WHERE kind = 'merge_request.prepare'",
    )
    .await;
    assert!(runs(&w, &head).await.is_empty());
    let cursor = std::sync::atomic::AtomicI64::new(0);
    let next = crate::worker::prepare_sweep::sweep(&w.t.db, &cursor, 50)
        .await
        .expect("sweep");
    assert_eq!(next, crate::worker::supervise::Next::AfterPeriod);
    let answered = forge_db::checks::check_runs(&w.t.db, w.project, &oid(&head))
        .await
        .expect("runs");
    for name in [
        forge_core::checks::RISK_CHECK,
        forge_core::checks::SPEC_LINT_CHECK,
        forge_core::checks::SPEC_TRACE_CHECK,
        forge_core::checks::DOC_LINT_CHECK,
        forge_core::checks::CI_LINT_CHECK,
    ] {
        let run = answered
            .iter()
            .find(|r| r.name.as_str() == name)
            .unwrap_or_else(|| panic!("{name} answered: {answered:?}"));
        assert_eq!(run.conclusion, Some(forge_core::CheckConclusion::Error));
        assert!(run.summary.contains("FG-DB-0007"), "{}", run.summary);
    }
    // Answered: the next sweep writes nothing more.
    crate::worker::prepare_sweep::sweep(&w.t.db, &cursor, 50)
        .await
        .expect("again");
    let again = forge_db::checks::check_runs(&w.t.db, w.project, &oid(&head))
        .await
        .expect("runs");
    assert!(again.iter().all(|r| r.revision == 1), "{again:?}");
    w.t.drop_now().await;
}

/// The git processes one open-and-drain of a merge request started, by
/// subcommand (the debug events `forge.git.spawn` on this thread).
async fn spawns_of(w: &World, source: &str) -> (StoredMergeRequest, Vec<(String, usize)>) {
    let cap = crate::worker::loop_tests::Captured::default();
    let guard = cap.install();
    let mr = w.open(source, "main").await;
    w.drain().await;
    drop(guard);
    let mut counts: std::collections::BTreeMap<String, usize> = Default::default();
    for e in cap.events() {
        if e["fields"]["message"] == "forge.git.spawn" {
            let sub = e["fields"]["subcommand"].as_str().unwrap_or("?").to_owned();
            *counts.entry(sub).or_default() += 1;
        }
    }
    (mr, counts.into_iter().collect())
}

fn count(spawns: &[(String, usize)], sub: &str) -> usize {
    spawns.iter().find(|(s, _)| s == sub).map_or(0, |(_, n)| *n)
}

/// Merge load test 2026-11-29 §11 (ADR-0037 Amendment 2026-11-29 c): the
/// prepare of a document merge request asked git five times for one merge
/// base (version bases, mergeability, risk, spec, conflict scan) and
/// indexed the merge base again for every merge request on the same target
/// tip. Now the merge base of (tip, head) is asked once (the spec step's
/// (head, tip) is its own question), the second merge request on the same
/// base reads only its own head's tags, and both get the same answers.
#[tokio::test]
async fn a_second_doc_mr_on_the_same_base_asks_git_less() {
    let mut w = World::new().await;
    let mut files: Vec<(String, String)> = (0..20)
        .map(|i| (format!("d{i:03}.md"), format!("# Doc {i}\n\nbody\n")))
        .collect();
    files.push(("README".to_owned(), "base\n".to_owned()));
    let all: Vec<(&str, &str)> = files
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    let base = commit_on(&w.path, None, &all);
    w.push("main", Some(&base)).await;
    w.drain().await;
    let mut heads = Vec::new();
    for (source, doc, text) in [
        ("one", 3, "# Doc 3\n\none\n"),
        ("two", 7, "# Doc 7\n\ntwo\n"),
    ] {
        let mut changed = all.clone();
        changed[doc].1 = text;
        let head = commit_on(&w.path, Some(&base), &changed);
        w.push(source, Some(&head)).await;
        heads.push(head);
    }
    let (one, first) = spawns_of(&w, "one").await;
    let (two, second) = spawns_of(&w, "two").await;
    // Before: five merge-base processes per merge request, and the base's
    // tags read again for the second one.
    assert!(count(&first, "merge-base") <= 2, "{first:?}");
    assert!(count(&second, "merge-base") <= 2, "{second:?}");
    assert!(
        count(&second, "grep") < count(&first, "grep"),
        "the base index is kept: {first:?} / {second:?}"
    );
    let (mine, theirs) = (runs(&w, &heads[0]).await, runs(&w, &heads[1]).await);
    assert!(
        mine.iter()
            .any(|(name, _, _)| name == forge_core::checks::SPEC_TRACE_CHECK),
        "{mine:?}"
    );
    assert_eq!(mine, theirs, "the same answers");
    for mr in [&one, &two] {
        assert_eq!(w.status(mr).await.status, MergeabilityStatus::CanBeMerged);
    }
    w.t.drop_now().await;
}

/// The git processes of the prepare job's steps by (step, subcommand):
/// the spawn events inside a `forge.review.prepare_step` span.
fn spawns_by_step(events: &[serde_json::Value]) -> Vec<((String, String), usize)> {
    let mut counts: std::collections::BTreeMap<(String, String), usize> = Default::default();
    for e in events {
        if e["fields"]["message"] != "forge.git.spawn" {
            continue;
        }
        let Some(step) = e["spans"].as_array().and_then(|spans| {
            spans
                .iter()
                .find(|s| s["name"] == "forge.review.prepare_step")
                .and_then(|s| s["step"].as_str())
        }) else {
            continue;
        };
        let sub = e["fields"]["subcommand"].as_str().unwrap_or("?").to_owned();
        *counts.entry((step.to_owned(), sub)).or_default() += 1;
    }
    counts.into_iter().collect()
}

/// A commit of `files` (nested paths) on `parent` in the bare `repo`,
/// built through a temporary index (test setup only; synthetic content).
fn nested_commit(
    repo: &std::path::Path,
    parent: Option<&str>,
    files: &[(String, String)],
) -> String {
    use std::io::Write as _;
    let index = tempfile::tempdir().expect("index dir");
    let index_file = index.path().join("index");
    let git = |args: &[&str], input: Option<&[u8]>| -> String {
        let mut child = std::process::Command::new("git")
            .arg("--git-dir")
            .arg(repo)
            .args(args)
            .env("GIT_INDEX_FILE", &index_file)
            .env("GIT_AUTHOR_NAME", "forge-test")
            .env("GIT_AUTHOR_EMAIL", "forge-test@example.invalid")
            .env("GIT_COMMITTER_NAME", "forge-test")
            .env("GIT_COMMITTER_EMAIL", "forge-test@example.invalid")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("git");
        let mut stdin = child.stdin.take().expect("stdin");
        if let Some(input) = input {
            stdin.write_all(input).expect("write");
        }
        drop(stdin);
        let out = child.wait_with_output().expect("wait");
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8(out.stdout)
            .expect("utf8")
            .trim()
            .to_owned()
    };
    for (path, content) in files {
        let blob = git(&["hash-object", "-w", "--stdin"], Some(content.as_bytes()));
        let info = format!("100644,{blob},{path}");
        git(&["update-index", "--add", "--cacheinfo", &info], None);
    }
    let tree = git(&["write-tree"], None);
    let mut args = vec!["commit-tree", tree.as_str(), "-m", "synthetic"];
    if let Some(p) = parent {
        args.extend(["-p", p]);
    }
    git(&args, None)
}

fn of_sub(by_step: &[((String, String), usize)], sub: &str) -> usize {
    by_step
        .iter()
        .filter(|((_, s), _)| s == sub)
        .map(|(_, n)| *n)
        .sum()
}

/// Merge load test 2026-11-29 §12/§15 (ADR-0037 Amendment 2026-11-29 d):
/// a document merge request's prepare asked `for-each-ref` once per ref it
/// needed, in every step. Now the refs the job reads before it writes are
/// read once per job and handed to the steps; a step reads a ref again
/// only after this job moved it. The per-step counts are in the job's
/// log line (`*_git_spawns`) and match the spawn events of its spans.
#[tokio::test]
async fn a_doc_mr_prepare_reads_its_refs_once() {
    let mut w = World::new().await;
    // The load test's document repository (ops/loadtest/docs-fixture.mjs,
    // synthetic): one doctype and typed procedure documents.
    let doc = |i: usize, body: &str| {
        format!(
            "---\ndoctype: lt.procedure\nid: LT-{i:04}\ntitle: synthetic {i}\n\
             owner: qa-team\nclassification: internal\n---\n\n## 目的\n\n{body}\n\n\
             ## 手順\n\n::: step S-1 role=worker\nstep 1\n:::\n\n## 記録\n\nrecord\n"
        )
    };
    let mut files: Vec<(String, String)> = (0..20)
        .map(|i| (format!("docs/procedures/LT-{i:04}.md"), doc(i, "base")))
        .collect();
    files.push((
        ".forge/doctypes/lt.procedure.yml".to_owned(),
        "name: lt.procedure\nversion: 1\nid_pattern: '^LT-\\d{4}$'\nsections:\n  \
         - { title: 目的 }\n  - { title: 手順, blocks: [step] }\n  - { title: 記録 }\n\
         blocks:\n  step:\n    id_pattern: '^S-\\d{1,2}$'\n    attrs:\n      \
         role: { type: text, required: true }\n"
            .to_owned(),
    ));
    files.push(("README".to_owned(), "base\n".to_owned()));
    let base = nested_commit(&w.path, None, &files);
    w.push("main", Some(&base)).await;
    w.drain().await;
    files[3].1 = doc(3, "changed");
    let head = nested_commit(&w.path, Some(&base), &files);
    w.push("one", Some(&head)).await;
    let cap = crate::worker::loop_tests::Captured::default();
    let guard = cap.install();
    let mr = w.open("one", "main").await;
    w.drain().await;
    drop(guard);
    let events = cap.events();
    let by_step = spawns_by_step(&events);
    let prepared: Vec<&serde_json::Value> = events
        .iter()
        .filter(|e| e["fields"]["event"] == "forge.review.prepared")
        .collect();
    assert_eq!(prepared.len(), 1, "{prepared:?}");
    let line = &prepared[0]["fields"];
    let total: usize = by_step.iter().map(|(_, n)| *n).sum();
    let logged: u64 = ["refresh", "mergeability", "checks"]
        .iter()
        .map(|s| line[format!("{s}_git_spawns")].as_u64().expect("logged"))
        .sum();
    assert_eq!(logged, u64::try_from(total).expect("count"), "{by_step:?}");
    let of = |step: &str, sub: &str| {
        by_step
            .iter()
            .find(|((st, su), _)| st == step && su == sub)
            .map_or(0, |(_, n)| *n)
    };
    // Before (main 25dd15af, this fixture): 27 processes — `for-each-ref`
    // 7 (refresh 3, mergeability 2, checks 2), `ls-tree` 7, `merge-base` 2.
    // Then (Amendment d) one ref read in refresh, and the merge ref's read
    // under its lock before that ref is written; no ref read in the checks
    // (18). ADR-0037 Amendment 2026-11-30 j: the merge ref's swap starts
    // from the snapshot's value (git checks it), the trees are listed and
    // the files read through the long-lived `cat-file` processes (their
    // `cat-file` here: each started once), the `.forge-ci.yml` probe too.
    assert_eq!(of("refresh", "for-each-ref"), 1, "{by_step:?}");
    assert_eq!(of("mergeability", "for-each-ref"), 0, "{by_step:?}");
    assert_eq!(of("checks", "for-each-ref"), 0, "{by_step:?}");
    assert_eq!(of_sub(&by_step, "merge-base"), 1, "{by_step:?}");
    assert_eq!(of_sub(&by_step, "ls-tree"), 0, "{by_step:?}");
    assert!(total <= 12, "27, then 18 before: {by_step:?}");
    assert_eq!(w.status(&mr).await.status, MergeabilityStatus::CanBeMerged);
    assert!(!runs(&w, &head).await.is_empty());
    w.t.drop_now().await;
}

/// ADR-0037 Amendment 2026-11-29 d: the snapshot is only a first plan's
/// start. A hidden ref changed after it was read (here: written by a sync
/// in between) makes the transaction's compare-and-swap fail; the sync
/// then plans again from git — never from the snapshot — and ends with the
/// refs the committed versions want.
#[tokio::test]
async fn a_stale_snapshot_of_the_hidden_refs_is_caught_by_the_compare_and_swap() {
    let mut w = World::new().await;
    let base = main(&mut w).await;
    let head = branch(
        &mut w,
        &base,
        "feature",
        &[(
            "notes.md", "# Notes
",
        )],
    )
    .await;
    let mr = w.open("feature", "main").await;
    w.drain().await;
    let refs = forge_review::VersionRefs::new(
        w.storage.git.clone(),  // clone: the refs own their handles
        w.storage.root.clone(), // clone: as git
    );
    let hidden = format!("refs/merge-requests/{}", mr.iid);
    let listed = || {
        let out = std::process::Command::new("git")
            .arg("--git-dir")
            .arg(&w.path)
            .args(["for-each-ref", "--format=%(objectname) %(refname)", &hidden])
            .output()
            .expect("git");
        String::from_utf8(out.stdout).expect("utf8")
    };
    let wanted = listed();
    assert!(wanted.contains(&head), "{wanted}");
    // The version refs gone (the merge ref is not the sync's), then read
    // into a snapshot ...
    for line in wanted.lines().filter(|l| !l.ends_with("/merge")) {
        let name = line.split(' ').nth(1).expect("name");
        let ok = std::process::Command::new("git")
            .arg("--git-dir")
            .arg(&w.path)
            .args(["update-ref", "-d", name])
            .status()
            .expect("git");
        assert!(ok.success());
    }
    let rid = forge_core::RequestId::parse("req-stale").expect("id");
    let mut lock = forge_db::review::lock_version_refs(&w.t.db, mr.id)
        .await
        .expect("lock");
    let source = forge_core::RefName::parse("refs/heads/feature").expect("ref");
    let target = forge_core::RefName::parse("refs/heads/main").expect("ref");
    let stale = refs
        .snapshot(w.repo, (&source, &target, mr.iid), lock.deadline())
        .await
        .expect("snapshot");
    // ... and written back before the sync that holds the snapshot.
    let fresh = refs
        .sync_locked(&mut lock, w.repo, &rid)
        .await
        .expect("sync")
        .expect("open");
    assert!(fresh.changes > 0);
    let cap = crate::worker::loop_tests::Captured::default();
    let guard = cap.install();
    let again = refs
        .sync_locked_known(&mut lock, w.repo, &rid, Some(&stale))
        .await;
    drop(guard);
    lock.release().await;
    let again = again.expect("planned again from git").expect("open");
    assert_eq!(again.changes, 0, "git already holds the wanted refs");
    assert_eq!(listed(), wanted);
    assert!(
        cap.events()
            .iter()
            .any(|e| e["fields"]["event"] == "forge.review.version_refs_retry"),
        "the refused transaction was logged and planned again"
    );
    w.t.drop_now().await;
}

/// The git processes of one open-and-drain by (prepare step, or `other`
/// for the jobs after it, subcommand), the long-lived `cat-file` starts
/// left out (each starts once per repository and browser).
fn one_shot_spawns(events: &[serde_json::Value]) -> Vec<((String, String), usize)> {
    let mut counts: std::collections::BTreeMap<(String, String), usize> = Default::default();
    for e in events {
        if e["fields"]["message"] != "forge.git.spawn" || e["fields"]["kind"] == "batch" {
            continue;
        }
        let step = e["spans"]
            .as_array()
            .and_then(|spans| {
                spans
                    .iter()
                    .find(|s| s["name"] == "forge.review.prepare_step")
                    .and_then(|s| s["step"].as_str())
            })
            .unwrap_or("other");
        let sub = e["fields"]["subcommand"].as_str().unwrap_or("?").to_owned();
        *counts.entry((step.to_owned(), sub)).or_default() += 1;
    }
    counts.into_iter().collect()
}

/// Merge load test 2026-11-30 §21 (ADR-0037 Amendment 2026-11-30 j): a
/// document merge request on a target tip the worker already read, with
/// the changed-path sets on (as `forge worker` runs), started 15 git
/// processes in its prepare and 3 in its conflict scan. Now the trees are
/// listed and the files read through the long-lived `cat-file` processes
/// (no `ls-tree`, no `cat-file --batch`), the `.forge-ci.yml` probe of the
/// merge result too, the merge ref's swap starts from the prepare's one
/// ref read (no second `for-each-ref`), and the conflict scan's two diffs
/// of (merge base, head) are the mergeability step's kept `--raw` diff.
/// The answers are the same: mergeable, the same check runs as the first
/// merge request's, the merge ref at the merge result. ADR-0037 Amendment
/// 2026-11-30 k: the mergeability step's two `--raw` diffs (merge base →
/// head, tip → merged tree) are built from the tree objects through the
/// long-lived `cat-file` (no `diff-tree`; 10 → 8).
#[tokio::test]
async fn a_doc_mr_on_a_known_tip_prepares_and_scans_with_fewer_git_processes() {
    let mut w = World::with_paths(Some(2000)).await;
    let doc = |i: usize, body: &str| {
        format!(
            "---\ndoctype: lt.procedure\nid: LT-{i:04}\ntitle: synthetic {i}\n\
             owner: qa-team\nclassification: internal\n---\n\n## 目的\n\n{body}\n\n\
             ## 手順\n\n::: step S-1 role=worker\nstep 1\n:::\n\n## 記録\n\nrecord\n"
        )
    };
    let mut files: Vec<(String, String)> = (0..20)
        .map(|i| (format!("docs/procedures/LT-{i:04}.md"), doc(i, "base")))
        .collect();
    files.push((
        ".forge/doctypes/lt.procedure.yml".to_owned(),
        "name: lt.procedure\nversion: 1\nid_pattern: '^LT-\\d{4}$'\nsections:\n  \
         - { title: 目的 }\n  - { title: 手順, blocks: [step] }\n  - { title: 記録 }\n\
         blocks:\n  step:\n    id_pattern: '^S-\\d{1,2}$'\n    attrs:\n      \
         role: { type: text, required: true }\n"
            .to_owned(),
    ));
    files.push(("README".to_owned(), "base\n".to_owned()));
    let base = nested_commit(&w.path, None, &files);
    w.push("main", Some(&base)).await;
    w.drain().await;
    let mut heads = Vec::new();
    for (k, source) in ["one", "two"].iter().enumerate() {
        let mut changed = files.clone();
        changed[k + 3].1 = doc(k + 3, "changed");
        let head = nested_commit(&w.path, Some(&base), &changed);
        w.push(source, Some(&head)).await;
        heads.push(head);
    }
    let mut mrs = Vec::new();
    let mut counted = Vec::new();
    for source in ["one", "two"] {
        let cap = crate::worker::loop_tests::Captured::default();
        let guard = cap.install();
        mrs.push(w.open(source, "main").await);
        w.drain().await;
        drop(guard);
        counted.push(one_shot_spawns(&cap.events()));
    }
    let second = &counted[1];
    let of = |step: &str, sub: &str| {
        second
            .iter()
            .find(|((st, su), _)| st == step && su == sub)
            .map_or(0, |(_, n)| *n)
    };
    let all = |sub: &str| of_sub(second, sub);
    assert_eq!(all("ls-tree"), 0, "{second:?}");
    assert_eq!(all("cat-file"), 0, "no one-shot cat-file: {second:?}");
    assert_eq!(of("mergeability", "for-each-ref"), 0, "{second:?}");
    assert_eq!(of("mergeability", "diff-tree"), 0, "{second:?}");
    assert_eq!(
        of("other", "diff-tree"),
        0,
        "the scan's diffs kept: {second:?}"
    );
    let prepare: usize = second
        .iter()
        .filter(|((st, _), _)| st != "other")
        .map(|(_, n)| *n)
        .sum();
    let total: usize = second.iter().map(|(_, n)| *n).sum();
    assert!(prepare <= 8, "15, then 10 before: {second:?}");
    assert!(total <= 9, "18, then 11 before: {second:?}");
    for mr in &mrs {
        assert_eq!(w.status(mr).await.status, MergeabilityStatus::CanBeMerged);
        let at = std::process::Command::new("git")
            .arg("--git-dir")
            .arg(&w.path)
            .args(["rev-parse", "--verify", "-q"])
            .arg(format!("refs/merge-requests/{}/merge", mr.iid))
            .output()
            .expect("git");
        assert!(at.status.success(), "the merge result's ref is written");
    }
    let (mine, theirs) = (runs(&w, &heads[0]).await, runs(&w, &heads[1]).await);
    assert!(!mine.is_empty());
    assert_eq!(mine, theirs, "the same answers");
    w.t.drop_now().await;
}
