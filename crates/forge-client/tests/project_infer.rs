#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)] // tests may fail loudly
//! Plan 24 P5: the project comes from `git remote get-url origin` when none
//! is given (CLI `--project`, MCP `project_id`); an explicit one wins; what
//! cannot be decided is an error, never a guess. Temp git repositories and a
//! local fake server; synthetic data.

mod common;

use common::{Mock, Out, Resp, Sandbox, TOKEN};
use serde_json::{json, Value};
use std::path::Path;
use std::process::Command;

const SETTINGS: &str =
    r#"{"allowed_methods":["merge"],"squash":"allowed","delete_source_branch":false}"#;

fn git(dir: &Path, args: &[&str]) {
    let st = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .status()
        .expect("git runs");
    assert!(st.success(), "git {args:?}");
}

/// A temp repository whose origin is `origin` (none when empty).
fn repo(origin: &str) -> tempfile::TempDir {
    let d = tempfile::tempdir().expect("tempdir");
    git(d.path(), &["init", "-q"]);
    if !origin.is_empty() {
        git(d.path(), &["remote", "add", "origin", origin]);
    }
    d
}

/// A server where `team/app` is project 42 and `team` a group.
fn server() -> Mock {
    Mock::start(|r| {
        let path = r.target.split('?').next().unwrap_or_default();
        let query = r.target.split_once('?').map(|(_, q)| q).unwrap_or_default();
        match path {
            "/api/v1/namespaces/resolve" if query == "path=team%2Fapp" => Resp::json(
                200,
                r#"{"namespace_id":9,"kind":"project","canonical_path":"team/app","moved":false,"project_id":42,"group_id":null,"user_id":null,"remainder":null}"#,
            ),
            "/api/v1/namespaces/resolve" if query == "path=team" => Resp::json(
                200,
                r#"{"namespace_id":3,"kind":"group","canonical_path":"team","moved":false,"project_id":null,"group_id":3,"user_id":null,"remainder":null}"#,
            ),
            "/api/v1/namespaces/resolve" => Resp::json(
                404,
                r#"{"error_code":"FG-REPO-0005","user_message":"x","request_id":"req-404"}"#,
            ),
            p if p.ends_with("/merge-settings") => Resp::json(200, SETTINGS),
            p if p.ends_with("/specs/trace") => Resp::json(200, r#"{"requirements":[]}"#),
            _ => Resp::json(
                404,
                r#"{"error_code":"FG-REPO-0005","user_message":"x","request_id":"r"}"#,
            ),
        }
    })
}

fn run_in(srv: &Mock, dir: &Path, args: &[&str]) -> Out {
    let d = dir.to_string_lossy().to_string();
    Sandbox::new().run_env(
        &srv.url,
        args,
        "",
        &[("GSTN_TOKEN", TOKEN), ("GSTN_REPO_DIR", d.as_str())],
    )
}

fn targets(srv: &Mock) -> Vec<String> {
    srv.seen().into_iter().map(|r| r.target).collect()
}

#[test]
fn the_origin_decides_the_project_when_none_is_given() {
    let srv = server();
    let r = repo(&format!("{}/team/app.git", srv.url));
    let o = run_in(&srv, r.path(), &["merge-settings", "show", "--json"]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert_eq!(
        targets(&srv),
        [
            "/api/v1/namespaces/resolve?path=team%2Fapp",
            "/api/v1/projects/42/merge-settings"
        ]
    );
    assert!(
        o.stderr.contains("team/app") && o.stderr.contains("42"),
        "{}",
        o.stderr
    );
    assert_eq!(o.json()["squash"], "allowed");
}

#[test]
fn an_explicit_project_wins() {
    let srv = server();
    let r = repo(&format!("{}/team/app.git", srv.url));
    let o = run_in(
        &srv,
        r.path(),
        &["merge-settings", "show", "--project", "7", "--json"],
    );
    assert_eq!(o.code, 0, "{}", o.all());
    assert_eq!(targets(&srv), ["/api/v1/projects/7/merge-settings"]);
}

#[test]
fn a_folder_without_a_repository_is_not_guessed() {
    let srv = server();
    let d = tempfile::tempdir().expect("tempdir");
    let o = run_in(&srv, d.path(), &["merge-settings", "show", "--json"]);
    assert_eq!(o.code, 2, "{}", o.all());
    assert_eq!(o.err_json()["error_code"], "FG-CLI-0012");
    assert!(o.err_json()["detail"]
        .as_str()
        .unwrap_or_default()
        .contains("not_a_git_repository"));
    assert!(srv.seen().is_empty(), "nothing is asked");
    // A repository without origin says so.
    let r = repo("");
    let o = run_in(&srv, r.path(), &["merge-settings", "show", "--json"]);
    assert_eq!(o.err_json()["error_code"], "FG-CLI-0012");
    assert!(o.err_json()["detail"]
        .as_str()
        .unwrap_or_default()
        .contains("no_origin"));
}

#[test]
fn an_origin_on_another_server_is_not_guessed() {
    let srv = server();
    let r = repo("https://github.com/team/app.git");
    let o = run_in(&srv, r.path(), &["merge-settings", "show", "--json"]);
    assert_eq!(o.code, 2, "{}", o.all());
    assert_eq!(o.err_json()["error_code"], "FG-CLI-0013");
    assert!(srv.seen().is_empty(), "the remote is never sent");
}

#[test]
fn an_origin_that_is_no_project_is_not_guessed() {
    let srv = server();
    for (path, reason) in [("nobody/else", "not_found"), ("team", "not_a_project")] {
        let r = repo(&format!("{}/{path}.git", srv.url));
        let o = run_in(&srv, r.path(), &["merge-settings", "show", "--json"]);
        assert_eq!(o.code, 2, "{}", o.all());
        let e = o.err_json();
        assert_eq!(e["error_code"], "FG-CLI-0014", "{path}");
        assert!(
            e["detail"].as_str().unwrap_or_default().contains(reason),
            "{e}"
        );
    }
    assert!(!targets(&srv).iter().any(|t| t.contains("merge-settings")));
}

// ── MCP ────────────────────────────────────────────────────────────────

fn mcp(srv: &Mock, dir: &Path, messages: &[Value]) -> Vec<Value> {
    let input: String = messages.iter().map(|m| format!("{m}\n")).collect();
    let d = dir.to_string_lossy().to_string();
    let o = Sandbox::new().run_env(
        &srv.url,
        &["mcp"],
        &input,
        &[("GSTN_TOKEN", TOKEN), ("GSTN_REPO_DIR", d.as_str())],
    );
    assert_eq!(o.code, 0, "{}", o.stderr);
    o.stdout
        .lines()
        .map(|l| serde_json::from_str(l).expect("json"))
        .collect()
}

fn call(id: i64, name: &str, arguments: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":arguments}})
}

#[test]
fn an_mcp_tool_without_project_id_uses_the_origin_once() {
    let srv = server();
    let r = repo(&format!("{}/team/app.git", srv.url));
    let out = mcp(
        &srv,
        r.path(),
        &[
            json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
            call(2, "get_trace_matrix", json!({})),
            call(3, "get_trace_matrix", json!({})),
            call(4, "get_trace_matrix", json!({"project_id": 7})),
        ],
    );
    let tools = out[0]["result"]["tools"].as_array().expect("tools");
    let trace = tools
        .iter()
        .find(|t| t["name"] == "get_trace_matrix")
        .expect("tool");
    let required = trace["inputSchema"]["required"]
        .as_array()
        .expect("required");
    assert!(!required.contains(&json!("project_id")), "{trace}");
    assert!(
        trace["inputSchema"]["properties"]["project_id"]["description"]
            .as_str()
            .unwrap_or_default()
            .contains("origin")
    );
    for id in [2, 3, 4] {
        let m = out.iter().find(|m| m["id"] == json!(id)).expect("answer");
        assert_eq!(m["result"]["isError"], false, "{m}");
    }
    assert_eq!(
        targets(&srv),
        [
            "/api/v1/namespaces/resolve?path=team%2Fapp",
            "/api/v1/projects/42/specs/trace",
            "/api/v1/projects/42/specs/trace",
            "/api/v1/projects/7/specs/trace",
        ],
        "resolved once, an explicit id wins"
    );
}

#[test]
fn an_mcp_tool_without_project_id_outside_a_repository_is_an_error() {
    let srv = server();
    let d = tempfile::tempdir().expect("tempdir");
    let out = mcp(&srv, d.path(), &[call(1, "get_trace_matrix", json!({}))]);
    let r = &out[0]["result"];
    assert_eq!(r["isError"], true, "{r}");
    assert_eq!(r["structuredContent"]["error_code"], "FG-CLI-0012");
    assert!(srv.seen().is_empty());
}
