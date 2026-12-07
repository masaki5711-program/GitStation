//! M3 X3 (plan 03 §7.1, plan 02 §2, ADR-0016 Amendment X3): a kanflow
//! project with several repositories, a shared spec repository in several
//! kanflow projects, one resolving binding per repository, the binding's
//! setting and the membership a shared binding granted. Synthetic data
//! only.

use super::*;

async fn bind_with(
    w: &World,
    project: ProjectId,
    external: &str,
    resolves: bool,
) -> Result<(BindOutcome, Binding), ForgeError> {
    bind_as_decided(
        &w.t.db,
        &ctx("req-bind-x3"),
        project,
        w.alice.user_id,
        &NewBinding {
            integration: w.integration,
            external_project_id: external,
            resolves_work_items: resolves,
        },
        None,
        |_| Ok(()),
    )
    .await
    .map(|(outcome, binding, ())| (outcome, binding))
}

async fn shared(w: &World, project: ProjectId, external: &str) -> Binding {
    let (outcome, binding) = bind_with(w, project, external, false)
        .await
        .unwrap_or_else(|e| panic!("shared bind {external}: {e:?}"));
    assert!(matches!(outcome, BindOutcome::Bound { .. }), "{outcome:?}");
    binding
}

async fn unbind_one(
    w: &World,
    project: ProjectId,
    binding: i64,
) -> Result<UnbindOutcome, ForgeError> {
    unbind_binding_decided(
        &w.t.db,
        &ctx("req-unbind-x3"),
        project,
        w.alice.user_id,
        w.integration,
        binding,
        None,
        |_| Ok(()),
    )
    .await
    .map(|(outcome, ())| outcome)
}

async fn set_resolving(
    w: &World,
    project: ProjectId,
    binding: i64,
    resolves: bool,
) -> Result<(BindingUpdate, Binding), ForgeError> {
    update_binding_decided(
        &w.t.db,
        &ctx("req-binding-change"),
        project,
        w.alice.user_id,
        w.integration,
        binding,
        resolves,
        None,
        |_| Ok(()),
    )
    .await
    .map(|(outcome, binding, ())| (outcome, binding))
}

async fn granted_of(t: &FreshDb, binding: i64) -> bool {
    sqlx::query_scalar(
        "SELECT granted_membership FROM forge.integration_bindings WHERE generation = $1",
    )
    .bind(binding)
    .fetch_one(t.db.write_pool())
    .await
    .expect("granted")
}

#[tokio::test]
async fn a_shared_spec_project_binds_to_two_kanflow_projects() {
    let w = world().await;
    let first = shared(&w, w.web, "P1").await;
    let second = shared(&w, w.web, "P2").await;
    assert!(first.id < second.id);
    assert!(!first.resolves_work_items);
    // One Reporter membership, granted by the first binding only.
    assert_eq!(
        role_of(&w.t, w.web, w.sa).await.as_deref(),
        Some("reporter")
    );
    assert!(first.granted_membership);
    assert!(!second.granted_membership);
    // The same pair again is unchanged; with the other setting refused.
    let (again, found) = bind_with(&w, w.web, "P1", false).await.expect("again");
    assert_eq!(again, BindOutcome::Unchanged);
    assert_eq!(found.id, first.id);
    let other = bind_with(&w, w.web, "P1", true)
        .await
        .expect_err("other setting");
    assert_eq!(other.code(), ErrorCode::BindingConflict);
    assert_eq!(
        ctx_of(&other, "reason").as_deref(),
        Some("bound_with_other_setting")
    );
    // The kanflow project lists its repositories with their paths.
    let api = project(&w.t, &w.alice, "api").await;
    bound(&w, api, w.integration, "P1").await;
    let p1 = external_bindings(&w.t.db, w.integration, Some("P1"))
        .await
        .expect("P1");
    let paths: Vec<_> = p1
        .iter()
        .map(|b| b.path.clone().unwrap_or_default())
        .collect();
    assert_eq!(paths, vec!["alice/api".to_owned(), "alice/web".to_owned()]);
    assert_eq!(
        p1.iter().filter(|b| b.binding.resolves_work_items).count(),
        1
    );
    assert_eq!(
        external_bindings(&w.t.db, w.integration, None)
            .await
            .expect("all")
            .len(),
        3
    );
    assert_eq!(
        binding(&w.t.db, w.integration, second.id)
            .await
            .expect("one"),
        Some(second)
    );
    w.t.drop_now().await;
}

#[tokio::test]
async fn a_repository_with_code_refuses_a_second_resolving_kanflow_project() {
    let w = world().await;
    bound(&w, w.web, w.integration, "P1").await;
    let e = bind_with(&w, w.web, "P2", true)
        .await
        .expect_err("second resolving kanflow project");
    assert_eq!(e.code(), ErrorCode::BindingConflict);
    assert_eq!(
        ctx_of(&e, "reason").as_deref(),
        Some("bound_to_other_external_project")
    );
    assert_eq!(project_bindings(&w.t.db, w.web).await.expect("b").len(), 1);
    w.t.drop_now().await;
}

/// 2026-12-07: shared bindings sit next to the resolving one (code + shared
/// spec), in either order; a second resolving one is still refused.
#[tokio::test]
async fn shared_bindings_sit_next_to_the_resolving_binding() {
    let w = world().await;
    // Code first, then shared ones.
    bound(&w, w.web, w.integration, "P1").await;
    let s2 = shared(&w, w.web, "P2").await;
    let s3 = shared(&w, w.web, "P3").await;
    assert!(!s2.resolves_work_items && !s3.resolves_work_items);
    // The membership was granted by the code binding; shared ones grant none.
    assert!(!s2.granted_membership && !s3.granted_membership);
    let all = project_bindings(&w.t.db, w.web).await.expect("b");
    assert_eq!(all.len(), 3);
    assert_eq!(all.iter().filter(|b| b.resolves_work_items).count(), 1);
    // Work items still resolve through the code binding only.
    let mut conn = w.t.db.write_pool().acquire().await.expect("conn");
    let resolving = crate::work_items::binding_of(&mut conn, w.web)
        .await
        .expect("binding")
        .expect("resolving");
    assert_eq!(resolving.external_project_id, "P1");
    drop(conn);
    // Shared first, then code.
    let api = project(&w.t, &w.alice, "api").await;
    shared(&w, api, "P2").await;
    let (outcome, code) = bind_with(&w, api, "P1", true)
        .await
        .expect("code beside shared");
    assert!(matches!(outcome, BindOutcome::Bound { .. }));
    assert!(code.resolves_work_items);
    // A second resolving one on either project: refused.
    let e = bind_with(&w, api, "P4", true)
        .await
        .expect_err("second resolving");
    assert_eq!(
        ctx_of(&e, "reason").as_deref(),
        Some("bound_to_other_external_project")
    );
    // Unbinding the code binding keeps the shared ones and the Reporter.
    let code_id = project_bindings(&w.t.db, w.web)
        .await
        .expect("b")
        .into_iter()
        .find(|b| b.resolves_work_items)
        .expect("code")
        .id;
    let out = unbind_one(&w, w.web, code_id).await.expect("unbind code");
    assert!(!out.membership_removed);
    assert_eq!(
        role_of(&w.t, w.web, w.sa).await.as_deref(),
        Some("reporter")
    );
    assert_eq!(project_bindings(&w.t.db, w.web).await.expect("b").len(), 2);
    w.t.drop_now().await;
}

#[tokio::test]
async fn unbinding_one_shared_binding_keeps_the_membership_until_the_last() {
    let w = world().await;
    let first = shared(&w, w.web, "P1").await;
    let second = shared(&w, w.web, "P2").await;
    let out = unbind_one(&w, w.web, first.id).await.expect("unbind first");
    assert!(!out.membership_removed);
    // The grant moved to the remaining binding; the Reporter stays.
    assert!(granted_of(&w.t, second.id).await);
    assert_eq!(
        role_of(&w.t, w.web, w.sa).await.as_deref(),
        Some("reporter")
    );
    // Another integration's binding id, or one already gone: not bound.
    let gone = unbind_one(&w, w.web, first.id).await.expect_err("gone");
    assert_eq!(gone.code(), ErrorCode::NotFound);
    let out = unbind_one(&w, w.web, second.id).await.expect("unbind last");
    assert!(out.membership_removed);
    assert_eq!(role_of(&w.t, w.web, w.sa).await, None);
    let actions = audit_actions(&w.t, w.web).await;
    assert_eq!(
        actions
            .iter()
            .filter(|a| *a == "integration.unbound")
            .count(),
        2,
        "{actions:?}"
    );
    w.t.drop_now().await;
}

#[tokio::test]
async fn a_shared_binding_becomes_resolving_beside_shared_ones_and_never_back() {
    let w = world().await;
    let first = shared(&w, w.web, "P1").await;
    let second = shared(&w, w.web, "P2").await;
    // 2026-12-07: the other shared binding no longer has to go first.
    let (outcome, changed) = set_resolving(&w, w.web, first.id, true)
        .await
        .expect("beside a shared one");
    assert_eq!(outcome, BindingUpdate::Updated);
    assert!(changed.resolves_work_items);
    let (outcome, _) = set_resolving(&w, w.web, first.id, true)
        .await
        .expect("same value");
    assert_eq!(outcome, BindingUpdate::Unchanged);
    // The other shared one cannot become a second resolving binding.
    let e = set_resolving(&w, w.web, second.id, true)
        .await
        .expect_err("second resolving");
    assert_eq!(e.code(), ErrorCode::BindingConflict);
    assert_eq!(
        ctx_of(&e, "reason").as_deref(),
        Some("bound_to_other_external_project")
    );
    let e = set_resolving(&w, w.web, first.id, false)
        .await
        .expect_err("fixed");
    assert_eq!(e.code(), ErrorCode::BindingConflict);
    assert_eq!(ctx_of(&e, "reason").as_deref(), Some("resolution_fixed"));
    let absent = set_resolving(&w, w.web, first.id + 1000, true)
        .await
        .expect_err("absent");
    assert_eq!(absent.code(), ErrorCode::NotFound);
    assert!(audit_actions(&w.t, w.web)
        .await
        .contains(&"integration.binding_changed".to_owned()));
    w.t.drop_now().await;
}

#[tokio::test]
async fn work_items_resolve_only_through_the_resolving_binding() {
    let w = world().await;
    shared(&w, w.web, "P1").await;
    let mut conn = w.t.db.write_pool().acquire().await.expect("conn");
    assert_eq!(
        crate::work_items::binding_of(&mut conn, w.web)
            .await
            .expect("binding"),
        None,
        "a shared spec project detects no work items"
    );
    let api = project(&w.t, &w.alice, "api").await;
    bound(&w, api, w.integration, "P1").await;
    let resolving = crate::work_items::binding_of(&mut conn, api)
        .await
        .expect("binding")
        .expect("resolving");
    assert_eq!(resolving.external_project_id, "P1");
    drop(conn);
    w.t.drop_now().await;
}

/// Review (database MEDIUM): the schema itself keeps one resolving binding
/// per project (deferred constraint trigger
/// `integration_bindings_resolving_alone`, relaxed 2026-12-07 so shared rows
/// may sit beside it), whichever row comes first.
#[tokio::test]
async fn a_resolving_binding_is_alone_on_its_project_in_the_schema() {
    let w = world().await;
    let mut su = w.t.superuser().await;
    let row = |external: &str, resolves: bool| {
        format!(
            "INSERT INTO forge.integration_bindings (integration_id, project_id, \
             external_project_id, granted_membership, resolves_work_items) \
             VALUES ({}, {}, '{external}', false, {resolves})",
            w.integration.get(),
            w.web.get()
        )
    };
    let immediate = "SET CONSTRAINTS forge.integration_bindings_resolving_alone IMMEDIATE";
    // 2026-12-07 (20270122150000): a resolving row and shared rows sit
    // together, in either order.
    for (first, second) in [(true, false), (false, true)] {
        let setup = format!("{immediate}; {}", row("P1", first));
        assert_eq!(
            refusal(&mut su, &setup, &row("P2", second)).await,
            None,
            "first resolves={first}"
        );
    }
    // Shared rows together pass; a resolving row alone passes.
    let shared = format!("{immediate}; {}", row("P1", false));
    assert_eq!(refusal(&mut su, &shared, &row("P2", false)).await, None);
    assert_eq!(refusal(&mut su, immediate, &row("P1", true)).await, None);
    // Turning a shared row into a second resolving one: refused (the
    // partial unique index answers first; the deferred trigger is the
    // second backstop).
    let two = format!("{immediate}; {}; {}", row("P1", true), row("P2", false));
    assert_eq!(
        refusal(
            &mut su,
            &two,
            "UPDATE forge.integration_bindings SET resolves_work_items = true \
             WHERE external_project_id = 'P2'"
        )
        .await,
        Some((
            "23505".into(),
            "integration_bindings_one_resolving_per_project".into()
        ))
    );
    w.t.drop_now().await;
}

/// Review (security LOW c): the repository search's candidates come by
/// page after a path, so a page of projects the caller cannot bind does
/// not end a search.
#[tokio::test]
async fn the_search_candidates_page_by_path() {
    let w = world().await;
    for name in ["spec-a", "spec-b", "spec-c"] {
        project(&w.t, &w.alice, name).await;
    }
    let page = |after: Option<&'static str>| {
        let w = &w;
        async move {
            crate::lists::project_search(&w.t.db, w.alice.user_id, "SPEC", after, 2)
                .await
                .expect("search")
                .into_iter()
                .map(|r| r.path.full_path())
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(page(None).await, vec!["alice/spec-a", "alice/spec-b"]);
    assert_eq!(page(Some("alice/spec-b")).await, vec!["alice/spec-c"]);
    let bad = crate::lists::project_search(&w.t.db, w.alice.user_id, "", None, 2)
        .await
        .expect_err("empty q");
    assert_eq!(bad.code(), ErrorCode::RequestInvalid);
    w.t.drop_now().await;
}
