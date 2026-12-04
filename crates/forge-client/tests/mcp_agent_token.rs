#![allow(clippy::expect_used, clippy::panic)] // tests may fail loudly
//! Plan 24 P5 review: `gstn mcp` acts only with a Claude Code (`is_agent`)
//! token — the one `gstn setup` stored, else `GSTN_AGENT_TOKEN` (checked
//! with the server once) — and never with a person's token unless
//! `GSTN_MCP_ALLOW_PERSONAL=1` says so (ADR-0017: an agent's stop rules
//! hang on the token). All data is synthetic.

mod common;

use common::{Mock, Resp, Sandbox, TOKEN};
use serde_json::Value;

const TRACE: &str = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"get_trace_matrix","arguments":{"project_id":7}}}"#;

fn server(is_agent: bool) -> Mock {
    Mock::start(move |r| {
        if r.target == "/api/v1/user" {
            Resp::json(
                200,
                &format!(
                    r#"{{"id":9,"username":"claude-pc","display_name":"Claude","is_admin":false,"is_agent":{is_agent},"token_scopes":["api"]}}"#
                ),
            )
        } else {
            Resp::json(200, r#"{"rows":[]}"#)
        }
    })
}

fn targets(srv: &Mock) -> Vec<String> {
    srv.seen().into_iter().map(|r| r.target).collect()
}

fn results(stdout: &str) -> Vec<Value> {
    stdout
        .lines()
        .map(|l| serde_json::from_str(l).expect("json"))
        .collect()
}

#[test]
fn mcp_without_an_agent_token_is_refused() {
    let srv = server(true);
    for extra in [vec![], vec![("GSTN_TOKEN", TOKEN)]] {
        let o = Sandbox::new().run_env(&srv.url, &["mcp"], &format!("{TRACE}\n"), &extra);
        assert_ne!(o.code, 0, "{}", o.all());
        assert!(o.stderr.contains("FG-CLI-0016"), "{}", o.stderr);
        assert!(o.stderr.contains("gstn setup"), "{}", o.stderr);
        assert!(o.stdout.is_empty(), "nothing served: {}", o.stdout);
    }
    assert!(targets(&srv).is_empty(), "no request: {:?}", targets(&srv));
}

#[test]
fn a_person_token_needs_the_explicit_opt_in() {
    let srv = server(false);
    let o = Sandbox::new().run_env(
        &srv.url,
        &["mcp"],
        &format!("{TRACE}\n"),
        &[("GSTN_TOKEN", TOKEN), ("GSTN_MCP_ALLOW_PERSONAL", "1")],
    );
    assert_eq!(o.code, 0, "{}", o.all());
    assert_eq!(results(&o.stdout)[0]["result"]["isError"], false);
    assert_eq!(targets(&srv), ["/api/v1/projects/7/specs/trace"]);
    assert!(o.stderr.contains("GSTN_MCP_ALLOW_PERSONAL"), "{}", o.stderr);
}

#[test]
fn the_agent_token_of_the_environment_is_checked_once() {
    let srv = server(true);
    let o = Sandbox::new().run_env(
        &srv.url,
        &["mcp"],
        &format!("{TRACE}\n{TRACE}\n"),
        &[("GSTN_AGENT_TOKEN", TOKEN)],
    );
    assert_eq!(o.code, 0, "{}", o.all());
    for r in results(&o.stdout) {
        assert_eq!(r["result"]["isError"], false, "{r}");
    }
    assert_eq!(
        targets(&srv),
        [
            "/api/v1/user",
            "/api/v1/projects/7/specs/trace",
            "/api/v1/projects/7/specs/trace"
        ]
    );
    for r in srv.seen() {
        assert_eq!(r.headers["authorization"], format!("Bearer {TOKEN}"));
    }
}

#[test]
fn a_person_token_given_as_the_agent_token_is_refused() {
    let srv = server(false);
    let o = Sandbox::new().run_env(
        &srv.url,
        &["mcp"],
        &format!("{TRACE}\n{TRACE}\n"),
        &[("GSTN_AGENT_TOKEN", TOKEN)],
    );
    assert_eq!(o.code, 0, "the server answers: {}", o.all());
    for r in results(&o.stdout) {
        assert_eq!(r["result"]["isError"], true, "{r}");
        assert_eq!(
            r["result"]["structuredContent"]["error_code"], "FG-CLI-0016",
            "{r}"
        );
    }
    assert_eq!(targets(&srv), ["/api/v1/user"], "asked once, nothing done");
}
