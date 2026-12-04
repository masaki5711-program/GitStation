#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)] // tests may fail loudly
//! Plan 24 P6: `gstn project kanflow` — the Kanflow project of a GitStation
//! project is its kanflow integration binding (never `.kanflow.json`, never
//! a guess). Synthetic data, a local fake server.

mod common;

use common::{Mock, Resp, Sandbox, TOKEN};
use std::path::Path;
use std::process::Command;

fn binding(external: &str, resolves: bool) -> String {
    format!(
        r#"{{"integration_id":3,"kind":"kanflow","project_id":42,"external_project_id":"{external}","granted_membership":true,"resolves_work_items":{resolves},"created_by":1,"created_at":"2026-12-01T00:00:00Z"}}"#
    )
}

/// Project 42 (`team/app`) has `items`; project 43 none.
fn server(items: String) -> Mock {
    Mock::start(move |r| match r.target.as_str() {
        "/api/v1/projects/42/integration-bindings" => {
            Resp::json(200, &format!(r#"{{"items":[{items}]}}"#))
        }
        "/api/v1/projects/43/integration-bindings" => Resp::json(200, r#"{"items":[]}"#),
        "/api/v1/namespaces/resolve?path=team%2Fapp" => Resp::json(
            200,
            r#"{"namespace_id":9,"kind":"project","canonical_path":"team/app","moved":false,"project_id":42,"group_id":null,"user_id":null,"remainder":null}"#,
        ),
        _ => Resp::json(
            404,
            r#"{"error_code":"FG-REPO-0005","user_message":"x","request_id":"r"}"#,
        ),
    })
}

fn gstn(srv: &Mock, args: &[&str], repo: Option<&Path>) -> common::Out {
    let d = repo.map(|p| p.to_string_lossy().to_string());
    let mut env = vec![("GSTN_TOKEN", TOKEN)];
    if let Some(d) = &d {
        env.push(("GSTN_REPO_DIR", d.as_str()));
    }
    Sandbox::new().run_env(&srv.url, args, "", &env)
}

#[test]
fn the_kanflow_project_comes_from_the_binding() {
    let srv = server(binding("KF-7", true));
    let o = gstn(
        &srv,
        &["project", "kanflow", "--project", "42", "--json"],
        None,
    );
    assert_eq!(o.code, 0, "{}", o.all());
    let v = o.json();
    assert_eq!(v["project_id"], 42);
    assert_eq!(v["kanflow_project_id"], "KF-7");
    assert_eq!(v["integration_id"], 3);
    assert_eq!(v["resolves_work_items"], true);

    let human = gstn(&srv, &["project", "kanflow", "--project", "42"], None);
    assert_eq!(human.code, 0, "{}", human.all());
    assert!(human.stdout.contains("KF-7"), "{}", human.stdout);
}

#[test]
fn the_code_repository_binding_wins_over_shared_specifications() {
    let items = format!("{},{}", binding("KF-SPEC", false), binding("KF-7", true));
    let srv = server(items);
    let o = gstn(
        &srv,
        &["project", "kanflow", "--project", "42", "--json"],
        None,
    );
    assert_eq!(o.code, 0, "{}", o.all());
    assert_eq!(o.json()["kanflow_project_id"], "KF-7");
}

#[test]
fn the_project_of_the_clone_is_used_when_none_is_given() {
    let srv = server(binding("KF-7", true));
    let d = tempfile::tempdir().expect("tempdir");
    for args in [
        vec!["init", "-q"],
        vec![
            "remote",
            "add",
            "origin",
            &format!("{}/team/app.git", srv.url),
        ],
    ] {
        let st = Command::new("git")
            .args(&args)
            .current_dir(d.path())
            .status()
            .expect("git");
        assert!(st.success());
    }
    let o = gstn(&srv, &["project", "kanflow", "--json"], Some(d.path()));
    assert_eq!(o.code, 0, "{}", o.all());
    assert_eq!(o.json()["kanflow_project_id"], "KF-7");
    assert!(o.stderr.contains("team/app (id 42)"), "{}", o.stderr);
}

#[test]
fn a_project_without_kanflow_is_not_guessed() {
    let srv = server(format!(
        "{},{}",
        binding("KF-A", false),
        binding("KF-B", false)
    ));
    for (project, reason) in [("43", "not_linked"), ("42", "ambiguous")] {
        let o = gstn(
            &srv,
            &["project", "kanflow", "--project", project, "--json"],
            None,
        );
        assert_eq!(o.code, 4, "{}", o.all());
        let e = o.err_json();
        assert_eq!(e["error_code"], "FG-CLI-0017", "{e}");
        assert!(
            e["detail"].as_str().unwrap_or_default().contains(reason),
            "{e}"
        );
    }
}
