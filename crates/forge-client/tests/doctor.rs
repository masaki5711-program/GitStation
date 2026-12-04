#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)] // tests may fail loudly
//! Plan 24 P6: `gstn doctor` — the PC connection checked in one command
//! (tokens stored and not expired, the server answers, Claude Code knows
//! `gstn mcp`, the folder's origin gives a project). Synthetic data.

mod common;

use common::{Mock, Resp, Sandbox, TOKEN};
use serde_json::Value;

fn check<'a>(report: &'a Value, name: &str) -> &'a Value {
    report["checks"]
        .as_array()
        .expect("checks")
        .iter()
        .find(|c| c["name"] == name)
        .unwrap_or_else(|| panic!("no check {name}: {report}"))
}

#[test]
fn doctor_without_setup_says_what_to_do() {
    let srv = Mock::start(|_| {
        Resp::json(
            401,
            r#"{"error_code":"FG-AUTH-0001","user_message":"x","request_id":"r"}"#,
        )
    });
    let o = Sandbox::new().run(&srv.url, &["doctor", "--json"], "");
    assert_eq!(o.code, 1, "{}", o.all());
    let report = o.json();
    assert_eq!(report["ok"], false);
    for name in ["personal_token", "agent_token"] {
        let c = check(&report, name);
        assert_eq!(c["status"], "fail", "{c}");
        assert!(
            c["fix"].as_str().unwrap_or_default().contains("gstn setup"),
            "{c}"
        );
    }
    assert_eq!(check(&report, "mcp")["status"], "warn");
    assert_eq!(check(&report, "origin")["status"], "skip");
    assert_eq!(o.err_json()["error_code"], "FG-CLI-0018");
    assert!(srv.seen().is_empty(), "no token: nothing asked");
}

#[test]
fn doctor_flags_tokens_in_the_environment() {
    let srv = Mock::start(|r| {
        if r.target == "/api/v1/user" {
            Resp::json(200, common::USER_JSON)
        } else {
            Resp::json(
                404,
                r#"{"error_code":"FG-REPO-0005","user_message":"x","request_id":"r"}"#,
            )
        }
    });
    let o = Sandbox::new().run_env(
        &srv.url,
        &["doctor", "--json"],
        "",
        &[("GSTN_TOKEN", TOKEN), ("GSTN_AGENT_TOKEN", TOKEN)],
    );
    let report = o.json();
    assert_eq!(check(&report, "environment")["status"], "warn");
    assert_eq!(check(&report, "server")["status"], "ok");
    // A person's token in GSTN_AGENT_TOKEN: gstn mcp would refuse it.
    let agent = check(&report, "agent_server");
    assert_eq!(agent["status"], "fail", "{agent}");
    assert!(
        agent["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("FG-CLI-0016"),
        "{agent}"
    );
    assert!(!o.all().contains(TOKEN), "never the token");
}

/// Review P6: the server's user name is shown sanitized (no terminal
/// escapes or line breaks from the server in the report).
#[test]
fn doctor_shows_the_server_user_name_sanitized() {
    let srv = Mock::start(|r| {
        if r.target == "/api/v1/user" {
            Resp::json(
                200,
                r#"{"id":7,"username":"al\u001b[31mice\nFAKE","display_name":"A","is_admin":false,"is_agent":true,"token_scopes":["api"]}"#,
            )
        } else {
            Resp::json(
                404,
                r#"{"error_code":"FG-REPO-0005","user_message":"x","request_id":"r"}"#,
            )
        }
    });
    let o = Sandbox::new().run_env(
        &srv.url,
        &["doctor", "--json"],
        "",
        &[("GSTN_TOKEN", TOKEN), ("GSTN_AGENT_TOKEN", TOKEN)],
    );
    let report = o.json();
    for name in ["server", "agent_server"] {
        let d = check(&report, name)["detail"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        assert!(!d.contains('\u{1b}') && !d.contains('\n'), "{name}: {d:?}");
    }
    let human = Sandbox::new().run_env(
        &srv.url,
        &["doctor"],
        "",
        &[("GSTN_TOKEN", TOKEN), ("GSTN_AGENT_TOKEN", TOKEN)],
    );
    assert!(!human.stdout.contains('\u{1b}'), "{:?}", human.stdout);
    assert!(!human.stdout.contains("\nFAKE"), "{:?}", human.stdout);
}
