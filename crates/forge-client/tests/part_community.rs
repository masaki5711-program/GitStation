#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // tests may fail loudly
//! ADR-0032 Amendment 2026-12-07: publishing a community part from Claude
//! Code. `gstn part check` runs the publish checks offline;
//! `gstn part publish --community` checks the project and the tag with read
//! APIs and names (or opens) the pre-filled web form — it never publishes.

mod common;
use common::{Mock, Resp, Sandbox, TOKEN, USER_JSON};

fn server() -> Mock {
    Mock::start(|r| {
        let path = r.target.split('?').next().unwrap_or_default();
        let query = r.target.split_once('?').map(|(_, q)| q).unwrap_or_default();
        let not_found = || {
            Resp::json(
                404,
                r#"{"error_code":"FG-REPO-0005","user_message":"x","request_id":"req-404"}"#,
            )
        };
        match path {
            "/api/v1/user" => Resp::json(200, USER_JSON),
            "/api/v1/namespaces/resolve" if query == "path=alice%2Fparts" => Resp::json(
                200,
                r#"{"namespace_id":9,"kind":"project","canonical_path":"alice/parts","moved":false,"project_id":42,"group_id":null,"user_id":null,"remainder":null}"#,
            ),
            "/api/v1/namespaces/resolve" if query == "path=alice%2Fteam" => Resp::json(
                200,
                r#"{"namespace_id":3,"kind":"group","canonical_path":"alice/team","moved":false,"project_id":null,"group_id":3,"user_id":null,"remainder":null}"#,
            ),
            // Like the real route: the spec is a URL tail (short ref name,
            // then a path); a full `refs/…` name resolves to nothing.
            "/api/v1/projects/42/repository/resolve" if query.starts_with("spec=refs%2F") => {
                Resp::json(
                    404,
                    r#"{"error_code":"FG-REPO-0023","user_message":"x","request_id":"req-404"}"#,
                )
            }
            "/api/v1/projects/42/repository/resolve" if query == "spec=notes%2Fv1.0.0" => {
                Resp::json(
                    200,
                    r#"{"ref":{"type":"tag","name":"notes/v1.0.0","full_name":"refs/tags/notes/v1.0.0","commit":"0123456789abcdef0123456789abcdef01234567"},"path":""}"#,
                )
            }
            // A branch `notes` with a path is not the tag.
            "/api/v1/projects/42/repository/resolve" if query == "spec=notes%2Fv2.0.0" => {
                Resp::json(
                    200,
                    r#"{"ref":{"type":"branch","name":"notes","full_name":"refs/heads/notes","commit":"0123456789abcdef0123456789abcdef01234567"},"path":"v2.0.0"}"#,
                )
            }
            // A branch of exactly the tag's name (branches resolve first)
            // is not the tag either.
            "/api/v1/projects/42/repository/resolve" if query == "spec=notes%2Fv3.0.0" => {
                Resp::json(
                    200,
                    r#"{"ref":{"type":"branch","name":"notes/v3.0.0","full_name":"refs/heads/notes/v3.0.0","commit":"0123456789abcdef0123456789abcdef01234567"},"path":""}"#,
                )
            }
            _ => not_found(),
        }
    })
}

fn login(sb: &Sandbox, host: &str) {
    let o = sb.run(
        host,
        &["auth", "login", "--with-token"],
        &format!("{TOKEN}\n"),
    );
    assert_eq!(o.code, 0, "login failed: {}", o.stderr);
}

/// Every request after login: reads only, never the publish endpoint.
fn after_login(srv: &Mock) -> Vec<String> {
    let seen = srv.seen();
    for r in &seen {
        assert_eq!(r.method, "GET", "only reads: {} {}", r.method, r.target);
        assert!(
            !r.target.contains("community-parts"),
            "publish route: {}",
            r.target
        );
    }
    seen.into_iter()
        .map(|r| r.target)
        .filter(|t| t != "/api/v1/user")
        .collect()
}

#[test]
fn part_publish_community_checks_project_and_tag_and_never_publishes() {
    let srv = server();
    let sb = Sandbox::new();
    login(&sb, &srv.url);
    let o = sb.run_env(
        &srv.url,
        &[
            "part",
            "publish",
            "--community",
            "notes",
            "--project",
            "/alice/parts/",
            "--version",
            "1.0.0",
            "--open",
            "--json",
        ],
        "",
        &[("GSTN_NO_BROWSER", "1")],
    );
    assert_eq!(o.code, 0, "{}", o.all());
    let v = o.json();
    assert_eq!(
        v["page"],
        "/-/marketplace?publish=community&name=notes&project=alice/parts&version=1.0.0&commit=0123456789abcdef0123456789abcdef01234567"
    );
    assert_eq!(v["web_session_only"], true);
    assert_eq!(v["checked"]["project_id"], 42);
    assert_eq!(v["checked"]["tag"], "notes/v1.0.0");
    // No browser here (GSTN_NO_BROWSER): said, not an error.
    assert_eq!(v["opened"], false);
    assert_eq!(
        after_login(&srv),
        [
            "/api/v1/namespaces/resolve?path=alice%2Fparts",
            "/api/v1/projects/42/repository/resolve?spec=notes%2Fv1.0.0",
        ]
    );
    let human = sb.run_env(
        &srv.url,
        &[
            "part",
            "publish",
            "--community",
            "notes",
            "--project",
            "alice/parts",
            "--version",
            "1.0.0",
            "--open",
        ],
        "",
        &[("GSTN_NO_BROWSER", "1")],
    );
    assert_eq!(human.code, 0, "{}", human.all());
    assert!(human.stdout.contains("press publish"), "{}", human.stdout);
    assert!(
        human.stdout.contains("no browser could be opened"),
        "{}",
        human.stdout
    );
}

#[test]
fn part_publish_community_refuses_a_missing_tag() {
    let srv = server();
    let sb = Sandbox::new();
    login(&sb, &srv.url);
    for (args, reason) in [
        (
            ["--project", "alice/parts", "--version", "1.0.1"],
            "reason=tag_not_found",
        ),
        // A branch where the tag should be is not the tag.
        (
            ["--project", "alice/parts", "--version", "2.0.0"],
            "reason=tag_not_found",
        ),
        (
            ["--project", "alice/parts", "--version", "3.0.0"],
            "reason=tag_not_found",
        ),
        (
            ["--project", "alice/none", "--version", "1.0.0"],
            "reason=project_not_found",
        ),
        (
            ["--project", "alice/team", "--version", "1.0.0"],
            "reason=not_a_project kind=group",
        ),
    ] {
        let mut argv = vec!["part", "publish", "--community", "notes"];
        argv.extend(args);
        argv.push("--json");
        let o = sb.run(&srv.url, &argv, "");
        assert_eq!(o.code, 4, "{args:?}: {}", o.all());
        let e = o.err_json();
        assert_eq!(e["error_code"], "FG-CLI-0019", "{args:?}");
        assert!(
            e["detail"].as_str().unwrap().contains(reason),
            "{args:?}: {e}"
        );
        assert!(
            o.stdout.is_empty(),
            "no page for a missing target: {}",
            o.stdout
        );
    }
    after_login(&srv);
}

#[test]
fn part_publish_community_refuses_bad_arguments_before_sending() {
    let srv = server();
    let sb = Sandbox::new();
    login(&sb, &srv.url);
    let before = srv.seen().len();
    for argv in [
        // Not x.y.z / not group/project.
        vec![
            "part",
            "publish",
            "--community",
            "notes",
            "--project",
            "alice/parts",
            "--version",
            "1.0",
        ],
        vec![
            "part",
            "publish",
            "--community",
            "notes",
            "--project",
            "parts",
            "--version",
            "1.0.0",
        ],
        vec![
            "part",
            "publish",
            "--community",
            "notes",
            "--project",
            "alice/../x",
            "--version",
            "1.0.0",
        ],
        // --project and --version go together, and only with --community.
        vec![
            "part",
            "publish",
            "--community",
            "notes",
            "--project",
            "alice/parts",
        ],
        vec![
            "part",
            "publish",
            "guard-hook",
            "--project",
            "alice/parts",
            "--version",
            "1.0.0",
        ],
        vec!["part", "publish", "guard-hook", "--open"],
    ] {
        let o = sb.run(&srv.url, &argv, "");
        assert_eq!(o.code, 2, "{argv:?}: {}", o.all());
    }
    assert_eq!(srv.seen().len(), before, "nothing is sent");
}

// ── gstn part check ─────────────────────────────────────────────────────

const TOML: &str = "slug = \"@alice/notes\"\nkind = \"skill\"\nversion = \"1.0.0\"\nfiles = [\".claude/skills/notes/SKILL.md\"]\n";
const GOOD: &str = "---\nname: notes\ndescription: Keep notes tidy\n---\n# Notes\n\nWrite one line per decision.\n";

fn part_dir(sb: &Sandbox, skill: &str) -> String {
    let dir = sb.dir.path().join("part");
    std::fs::create_dir_all(dir.join(".claude/skills/notes")).unwrap();
    std::fs::write(dir.join("part.toml"), TOML).unwrap();
    std::fs::write(dir.join(".claude/skills/notes/SKILL.md"), skill).unwrap();
    dir.to_str().unwrap().to_owned()
}

#[test]
fn part_check_community_passes_a_clean_part_offline() {
    let sb = Sandbox::new();
    let dir = part_dir(&sb, GOOD);
    // No host at all: offline.
    let o = sb.run("", &["part", "check", &dir, "--community", "--json"], "");
    assert_eq!(o.code, 0, "{}", o.all());
    let v = o.json();
    assert_eq!(v["tier"], "community");
    assert_eq!(v["slug"], "@alice/notes");
    assert_eq!(v["problems"], serde_json::json!([]));
}

#[test]
fn part_check_community_names_each_destructive_line() {
    let sb = Sandbox::new();
    let bad = format!("{GOOD}\n```sh\ngit push --force origin main\nsudo make install\n```\n");
    let dir = part_dir(&sb, &bad);
    let o = sb.run("", &["part", "check", &dir, "--community", "--json"], "");
    assert_eq!(o.code, 1, "{}", o.all());
    let v = o.json();
    let problems = v["problems"].as_array().unwrap();
    let subjects: Vec<&str> = problems
        .iter()
        .map(|p| {
            assert_eq!(p["error_code"], "FG-AGENT-0018");
            assert_eq!(p["reason"], "community_destructive_instruction");
            p["subject"].as_str().unwrap()
        })
        .collect();
    assert_eq!(
        subjects,
        [
            "git_force_push_main .claude/skills/notes/SKILL.md:10 rules=v2",
            "sudo .claude/skills/notes/SKILL.md:11 rules=v2",
        ]
    );
    assert!(o.stderr.contains("FG-AGENT-0018"), "{}", o.stderr);
    // The human form prints each problem too.
    let human = sb.run("", &["part", "check", &dir, "--community"], "");
    assert_eq!(human.code, 1);
    assert!(
        human.stdout.contains("git_force_push_main .claude/skills/notes/SKILL.md:10 rules=v2: community_destructive_instruction [FG-AGENT-0018]"),
        "{}",
        human.stdout
    );
}

#[test]
fn part_check_official_refuses_a_namespaced_slug_and_a_broken_dir() {
    let sb = Sandbox::new();
    let dir = part_dir(&sb, GOOD);
    let o = sb.run("", &["part", "check", &dir, "--json"], "");
    assert_eq!(o.code, 1, "{}", o.all());
    let v = o.json();
    assert_eq!(v["tier"], "official");
    assert_eq!(v["problems"][0]["reason"], "namespaced_slug_not_official");
    // No part.toml: not a valid part.
    std::fs::remove_file(sb.dir.path().join("part/part.toml")).unwrap();
    let o = sb.run("", &["part", "check", &dir, "--community", "--json"], "");
    assert_eq!(o.code, 1, "{}", o.all());
    assert_eq!(o.json()["slug"], serde_json::Value::Null);
}
