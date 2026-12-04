#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)] // tests may fail loudly
//! `gstn setup` and the renewal of PC tokens (plan 24 P4, ADR-0044) against
//! a local fake server and a fake browser. No real network; synthetic data.

mod common;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use common::{Mock, Req, Resp, Sandbox};
use forge_client::config::{Config, Overrides};
use forge_client::setup::{self, Callback, Options, Slot};
use forge_client::store::{Token, TokenStore};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use url::Url;

const PERSONAL: &str =
    "fgp_00000000000000a1_SYNTHETICpersonal0000000000000000000000000000000000000001";
const AGENT: &str = "fgp_00000000000000a2_SYNTHETICagent000000000000000000000000000000000000000002";
const RENEWED: &str = "fgp_00000000000000a3_SYNTHETICrenewed00000000000000000000000000000000000003";
const FAR: &str = "2999-01-01T00:00:00Z";
const PAST: &str = "2000-01-01T00:00:00Z";

fn connected(expires: &str) -> String {
    format!(
        r#"{{"status":"connected","interval":null,"connection":{{"device_id":5,"personal":{{"id":11,"public_id":"00000000000000a1","expires_at":"{expires}","token":"{PERSONAL}"}},"agent":{{"id":12,"public_id":"00000000000000a2","expires_at":"{expires}","token":"{AGENT}"}}}}}}"#
    )
}

fn status(s: &str, interval: u64) -> Resp {
    Resp::json(
        200,
        &format!(r#"{{"status":"{s}","interval":{interval},"connection":null}}"#),
    )
}

fn start_answer() -> Resp {
    Resp::json(
        200,
        r#"{"device_code":"fgd_SYNTHETIC","user_code":"BCDF-GHJK","verification_uri":"/-/connect/device","expires_in":30,"interval":1}"#,
    )
}

fn body_json(r: &Req) -> serde_json::Value {
    serde_json::from_str(&r.body).expect("json body")
}

fn config(sb: &Sandbox, host: &str) -> Config {
    let dir = sb.path().to_string_lossy().to_string();
    let host = host.to_string();
    let env = move |k: &str| match k {
        "GSTN_CONFIG_DIR" => Some(dir.clone()),
        "GSTN_HOST" => Some(host.clone()),
        _ => None,
    };
    Config::load(&env, &Overrides::default()).expect("config")
}

fn test_store(sb: &Sandbox) -> TokenStore {
    TokenStore::open(&sb.path(), "test-file").expect("store")
}

fn opts(device_code: bool) -> Options {
    Options {
        device_code,
        client_name: "WS-TEST".into(),
        callback_timeout: Duration::from_secs(10),
        poll_unit: Duration::from_millis(5),
    }
}

/// A browser that follows the consent page to the callback with `query`
/// (a function of the connect URL's own parameters).
fn browser(query: impl Fn(&Url) -> String + 'static) -> impl FnMut(&Url) -> bool {
    move |u: &Url| {
        let target = format!("/callback?{}", query(u));
        let addr = format!("127.0.0.1:{}", param(u, "redirect_port"));
        std::thread::spawn(move || get(&addr, &target));
        true
    }
}

fn param(u: &Url, k: &str) -> String {
    u.query_pairs()
        .find(|(n, _)| n == k)
        .map(|(_, v)| v.into_owned())
        .unwrap_or_else(|| panic!("no {k} in {u}"))
}

/// A raw GET; the answer's status line.
fn get(addr: &str, target: &str) -> String {
    let mut s = TcpStream::connect(addr).expect("connect");
    write!(s, "GET {target} HTTP/1.1\r\nHost: {addr}\r\n\r\n").expect("write");
    let mut out = String::new();
    let _ = s.read_to_string(&mut out);
    out.lines().next().unwrap_or_default().to_string()
}

fn silent(_: &str) -> forge_client::error::Result<()> {
    Ok(())
}

// ── the loopback callback ──────────────────────────────────────────────

/// RFC 8252 §8.9: a callback with a wrong or missing state is answered 400
/// and the wait goes on; only this setup's state ends it.
#[test]
fn a_callback_with_another_state_is_ignored() {
    let cb = Callback::listen().expect("listen");
    assert!(cb.port() >= 1024);
    let addr = format!("127.0.0.1:{}", cb.port());
    let t = std::thread::spawn(move || {
        let forged = get(&addr, "/callback?code=fga_x&state=forged");
        let missing = get(&addr, "/callback?error=access_denied");
        let real = get(&addr, "/callback?code=fga_real&state=the-real-state");
        (forged, missing, real)
    });
    let code = cb
        .wait("the-real-state", Duration::from_secs(10))
        .expect("the real callback");
    assert_eq!(code.as_str(), "fga_real");
    let (forged, missing, real) = t.join().expect("thread");
    assert!(forged.contains("400"), "{forged}");
    assert!(missing.contains("400"), "{missing}");
    assert!(real.contains("200"), "{real}");
}

/// A local client that trickles bytes cannot hold the wait past its
/// deadline (nor one connection past about 5 seconds).
#[test]
fn a_slow_local_client_cannot_hold_the_wait_past_the_deadline() {
    let cb = Callback::listen().expect("listen");
    let addr = format!("127.0.0.1:{}", cb.port());
    std::thread::spawn(move || {
        let mut s = TcpStream::connect(&addr).expect("connect");
        for _ in 0..100 {
            if s.write_all(b"G").is_err() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    });
    let started = std::time::Instant::now();
    let e = cb
        .wait("st", Duration::from_millis(700))
        .expect_err("timeout");
    assert!(e
        .detail()
        .unwrap_or_default()
        .contains("reason=callback_timeout"));
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn a_cancelled_consent_is_access_denied_and_other_paths_are_ignored() {
    let cb = Callback::listen().expect("listen");
    let addr = format!("127.0.0.1:{}", cb.port());
    let t = std::thread::spawn(move || {
        let favicon = get(&addr, "/favicon.ico");
        let cancel = get(&addr, "/callback?error=access_denied&state=st");
        (favicon, cancel)
    });
    let e = cb.wait("st", Duration::from_secs(10)).expect_err("denied");
    assert!(e
        .detail()
        .unwrap_or_default()
        .contains("reason=access_denied"));
    let (favicon, cancel) = t.join().expect("thread");
    assert!(favicon.contains("404"), "{favicon}");
    assert!(cancel.contains("200"), "{cancel}");
}

#[test]
fn a_browser_that_never_comes_back_times_out() {
    let cb = Callback::listen().expect("listen");
    let e = cb
        .wait("st", Duration::from_millis(200))
        .expect_err("timeout");
    assert_eq!(e.code_id(), "FG-CLI-0010");
    assert!(e
        .detail()
        .unwrap_or_default()
        .contains("reason=callback_timeout"));
}

#[test]
fn a_callback_without_a_code_is_invalid() {
    let cb = Callback::listen().expect("listen");
    let addr = format!("127.0.0.1:{}", cb.port());
    std::thread::spawn(move || get(&addr, "/callback?state=st"));
    let e = cb.wait("st", Duration::from_secs(10)).expect_err("invalid");
    assert!(e
        .detail()
        .unwrap_or_default()
        .contains("reason=callback_invalid"));
}

// ── the browser flow end to end ────────────────────────────────────────

#[test]
fn the_browser_flow_exchanges_the_code_once_with_the_verifier() {
    let mock = Mock::start(|r| match r.target.as_str() {
        "/api/v1/device-connections/token" => Resp::json(200, &connected(FAR)),
        _ => Resp::json(
            404,
            r#"{"error_code":"FG-REPO-0005","user_message":"x","request_id":"r"}"#,
        ),
    });
    let sb = Sandbox::new();
    let cfg = config(&sb, &mock.url);
    let seen_url = Arc::new(Mutex::new(None::<Url>));
    let keep = Arc::clone(&seen_url);
    let mut open = browser(move |u| {
        *keep.lock().expect("lock") = Some(u.clone());
        format!("code=fga_SYNTHETIC&state={}", param(u, "state"))
    });
    let (conn, flow) =
        setup::connect(&cfg, &opts(false), &mut open, &mut silent).expect("connected");
    assert_eq!(flow, "loopback");
    assert_eq!(conn.device_id, 5);

    let u = seen_url
        .lock()
        .expect("lock")
        .clone()
        .expect("browser opened");
    assert_eq!(u.path(), "/-/connect");
    assert_eq!(param(&u, "client_name"), "WS-TEST");
    let reqs = mock.seen();
    assert_eq!(reqs.len(), 1, "one exchange");
    let b = body_json(&reqs[0]);
    assert_eq!(b["grant_type"], "loopback");
    assert_eq!(b["code"], "fga_SYNTHETIC");
    assert_eq!(b["redirect_host"], "127.0.0.1");
    assert_eq!(b["redirect_port"].to_string(), param(&u, "redirect_port"));
    let verifier = b["code_verifier"].as_str().expect("verifier");
    assert_eq!(
        URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes())),
        param(&u, "code_challenge"),
        "S256(verifier) = the challenge the page got"
    );
    assert!(!reqs[0].headers.contains_key("authorization"), "anonymous");

    let store = test_store(&sb);
    let (backend, warnings) = setup::save_connection(&cfg, &store, &conn).expect("saved");
    assert_eq!(backend, "file");
    assert!(warnings.is_empty(), "{warnings:?}");
    let host = cfg.host_key();
    let personal = store
        .load(&Slot::Personal.key(&host), None)
        .expect("load")
        .expect("personal");
    let agent = store
        .load(&Slot::Agent.key(&host), None)
        .expect("load")
        .expect("agent");
    assert_eq!(personal.token.expose(), PERSONAL);
    assert_eq!(agent.token.expose(), AGENT);
    let meta = std::fs::read_to_string(sb.path().join("devices.toml")).expect("meta");
    assert!(meta.contains("device_id = 5") && meta.contains(FAR));
    assert!(!meta.contains("SYNTHETIC"), "no token in devices.toml");
}

#[test]
fn no_browser_falls_back_to_the_device_code() {
    let polls = Arc::new(AtomicUsize::new(0));
    let p = Arc::clone(&polls);
    let mock = Mock::start(move |r| match r.target.as_str() {
        "/api/v1/device-connections" => start_answer(),
        "/api/v1/device-connections/token" => {
            if p.fetch_add(1, Ordering::SeqCst) == 0 {
                status("authorization_pending", 1)
            } else {
                Resp::json(200, &connected(FAR))
            }
        }
        _ => Resp::json(404, "{}"),
    });
    let sb = Sandbox::new();
    let cfg = config(&sb, &mock.url);
    let mut said = Vec::new();
    let mut say = |m: &str| {
        said.push(m.to_string());
        Ok(())
    };
    let mut no_browser = |_: &Url| false;
    let (conn, flow) =
        setup::connect(&cfg, &opts(false), &mut no_browser, &mut say).expect("connected");
    assert_eq!((flow, conn.device_id), ("device_code", 5));
    let text = said.join("\n");
    assert!(text.contains("BCDF-GHJK"), "{text}");
    assert!(
        text.contains(&format!("{}/-/connect/device", mock.url)),
        "{text}"
    );
    let reqs = mock.seen();
    assert_eq!(body_json(&reqs[0])["client_name"], "WS-TEST");
    assert_eq!(body_json(&reqs[1])["grant_type"], "device_code");
    assert_eq!(body_json(&reqs[1])["device_code"], "fgd_SYNTHETIC");
}

// ── the device-code poll ───────────────────────────────────────────────

fn poll_with(answers: Vec<Resp>) -> (forge_client::error::Result<setup::Connection>, Vec<Req>) {
    let answers = Arc::new(Mutex::new(answers.into_iter()));
    let mock = Mock::start(move |r| match r.target.as_str() {
        "/api/v1/device-connections" => start_answer(),
        _ => answers
            .lock()
            .expect("lock")
            .next()
            .unwrap_or_else(|| status("expired_token", 1)),
    });
    let sb = Sandbox::new();
    let cfg = config(&sb, &mock.url);
    let mut never = |_: &Url| panic!("--device-code opens no browser");
    let r = setup::connect(&cfg, &opts(true), &mut never, &mut silent).map(|(c, _)| c);
    (r, mock.seen())
}

#[test]
fn slow_down_widens_the_interval_and_pending_keeps_polling() {
    let (r, reqs) = poll_with(vec![
        status("authorization_pending", 1),
        status("slow_down", 2),
        status("authorization_pending", 7),
        Resp::json(200, &connected(FAR)),
    ]);
    assert_eq!(r.expect("connected").device_id, 5);
    assert_eq!(reqs.len(), 5, "start + 4 polls");
}

#[test]
fn a_rate_limited_poll_is_retried() {
    let (r, _) = poll_with(vec![
        Resp::json(
            429,
            r#"{"error_code":"FG-WEB-0010","user_message":"x","request_id":"r"}"#,
        ),
        Resp::json(200, &connected(FAR)),
    ]);
    assert_eq!(r.expect("connected").device_id, 5);
}

#[test]
fn a_denied_or_expired_code_ends_the_setup() {
    for (s, reason) in [
        ("access_denied", "access_denied"),
        ("expired_token", "expired_token"),
    ] {
        let (r, _) = poll_with(vec![status("authorization_pending", 1), status(s, 1)]);
        let e = r.err().expect("refused");
        assert_eq!(e.code_id(), "FG-CLI-0010");
        assert!(
            e.detail()
                .unwrap_or_default()
                .contains(&format!("reason={reason}")),
            "{s}"
        );
    }
    let (r, _) = poll_with(vec![status("something_new", 1)]);
    assert!(r
        .err()
        .expect("refused")
        .detail()
        .unwrap_or_default()
        .contains("unknown_status"));
}

// ── gstn setup through the CLI, then renewal on use ────────────────────

struct Server {
    mock: Mock,
    rotates: Arc<AtomicUsize>,
}

/// A server with the device flow, `/api/v1/user` for either token, and a
/// rotate route answering `rotate`.
fn server(rotate: impl Fn() -> Resp + Send + 'static) -> Server {
    let rotates = Arc::new(AtomicUsize::new(0));
    let n = Arc::clone(&rotates);
    let mock = Mock::start(move |r| {
        let auth = r.headers.get("authorization").cloned().unwrap_or_default();
        match r.target.as_str() {
            "/api/v1/device-connections" => start_answer(),
            "/api/v1/device-connections/token" => Resp::json(200, &connected(FAR)),
            "/api/v1/user/device-token/rotate" => {
                n.fetch_add(1, Ordering::SeqCst);
                rotate()
            }
            "/api/v1/user" if auth == format!("Bearer {AGENT}") => Resp::json(
                200,
                &common::USER_JSON.replace(r#""is_agent":false"#, r#""is_agent":true"#),
            ),
            "/api/v1/user" if auth.starts_with("Bearer fgp_") => Resp::json(200, common::USER_JSON),
            "/api/v1/projects/7/specs/trace" if auth.starts_with("Bearer fgp_") => {
                Resp::json(200, r#"{"requirements":[]}"#)
            }
            _ => Resp::json(
                401,
                r#"{"error_code":"FG-AUTH-0001","user_message":"x","request_id":"r"}"#,
            ),
        }
    });
    Server { mock, rotates }
}

fn git_cfg(sb: &Sandbox) -> String {
    sb.dir
        .path()
        .join("gitconfig")
        .to_string_lossy()
        .to_string()
}

fn run_setup(sb: &Sandbox, s: &Server) -> common::Out {
    let g = git_cfg(sb);
    sb.run_env(
        &s.mock.url,
        &["setup", "--device-code", "--name", "WS-TEST", "--json"],
        "",
        &[("GIT_CONFIG_GLOBAL", g.as_str())],
    )
}

/// Make the stored tokens' expiry `when` (devices.toml holds no secret).
fn set_expiry(sb: &Sandbox, when: &str) {
    let p = sb.path().join("devices.toml");
    let text = std::fs::read_to_string(&p).expect("meta");
    std::fs::write(&p, text.replace(FAR, when)).expect("write meta");
}

fn renewed() -> Resp {
    Resp::json(
        201,
        &format!(
            r#"{{"id":13,"public_id":"00000000000000a3","expires_at":"{FAR}","token":"{RENEWED}"}}"#
        ),
    )
}

fn stored(sb: &Sandbox, host: &str, slot: Slot) -> String {
    let cfg = config(sb, host);
    test_store(sb)
        .load(&slot.key(&cfg.host_key()), None)
        .expect("load")
        .expect("stored")
        .token
        .expose()
        .to_string()
}

#[test]
fn setup_stores_both_tokens_and_sets_up_git() {
    let s = server(renewed);
    let sb = Sandbox::new();
    let out = run_setup(&sb, &s);
    assert_eq!(out.code, 0, "{}", out.all());
    let v = out.json();
    assert_eq!(v["device_id"], 5);
    assert_eq!(v["flow"], "device_code");
    assert!(v["git_config_key"]
        .as_str()
        .unwrap_or_default()
        .starts_with("credential."));
    assert!(out.stderr.contains("BCDF-GHJK"));
    assert!(!out.all().contains("SYNTHETICpersonal") && !out.all().contains("SYNTHETICagent"));
    assert_eq!(stored(&sb, &s.mock.url, Slot::Personal), PERSONAL);
    assert_eq!(stored(&sb, &s.mock.url, Slot::Agent), AGENT);
    let git = std::fs::read_to_string(git_cfg(&sb)).expect("git config");
    assert!(git.contains("auth git-credential"), "{git}");
}

#[test]
fn a_token_far_from_expiry_is_not_renewed() {
    let s = server(renewed);
    let sb = Sandbox::new();
    assert_eq!(run_setup(&sb, &s).code, 0);
    let out = sb.run(&s.mock.url, &["auth", "status"], "");
    assert_eq!(out.code, 0, "{}", out.all());
    assert_eq!(s.rotates.load(Ordering::SeqCst), 0);
}

#[test]
fn a_token_due_for_renewal_is_replaced_on_use() {
    let s = server(renewed);
    let sb = Sandbox::new();
    assert_eq!(run_setup(&sb, &s).code, 0);
    set_expiry(&sb, PAST);
    let out = sb.run(&s.mock.url, &["auth", "status"], "");
    assert_eq!(out.code, 0, "{}", out.all());
    assert_eq!(s.rotates.load(Ordering::SeqCst), 1);
    assert_eq!(stored(&sb, &s.mock.url, Slot::Personal), RENEWED);
    // The rotate call used the old token; the command then used the new one.
    let reqs = s.mock.seen();
    let rot = reqs
        .iter()
        .find(|r| r.target.ends_with("/rotate"))
        .expect("rotate");
    assert_eq!(rot.headers["authorization"], format!("Bearer {PERSONAL}"));
    let last = reqs.last().expect("user");
    assert_eq!(last.headers["authorization"], format!("Bearer {RENEWED}"));
    // The new expiry is far: the next use does not renew again.
    assert_eq!(sb.run(&s.mock.url, &["auth", "status"], "").code, 0);
    assert_eq!(s.rotates.load(Ordering::SeqCst), 1);
    // The agent token was not touched (it renews with its own use).
    assert_eq!(stored(&sb, &s.mock.url, Slot::Agent), AGENT);
}

#[test]
fn already_replaced_stops_rotation_and_asks_for_setup() {
    let s = server(|| {
        Resp::json(
            409,
            r#"{"error_code":"FG-AUTH-0034","user_message":"x","request_id":"req-409","reason":"already_replaced"}"#,
        )
    });
    let sb = Sandbox::new();
    assert_eq!(run_setup(&sb, &s).code, 0);
    set_expiry(&sb, PAST);
    let out = sb.run(&s.mock.url, &["auth", "status"], "");
    assert_eq!(out.code, 0, "the command goes on: {}", out.all());
    assert!(out.stderr.contains("FG-CLI-0011"), "{}", out.stderr);
    assert!(
        out.stderr.contains("reason=already_replaced"),
        "{}",
        out.stderr
    );
    assert!(out.stderr.contains("gstn setup"), "{}", out.stderr);
    assert!(out.stderr.contains("req-409"), "{}", out.stderr);
    // No more calls: the warning stays, the server is not asked again.
    let again = sb.run(&s.mock.url, &["auth", "status"], "");
    assert!(again.stderr.contains("FG-CLI-0011"));
    assert_eq!(s.rotates.load(Ordering::SeqCst), 1);
    assert_eq!(stored(&sb, &s.mock.url, Slot::Personal), PERSONAL);
    // `auth rotate` fails with it (the agent token, asked for the first
    // time, is refused the same way: a warning before the error).
    let rot = sb.run(&s.mock.url, &["auth", "rotate", "--json"], "");
    assert_ne!(rot.code, 0);
    let last = rot.stderr.trim().lines().last().unwrap_or_default();
    let e: serde_json::Value = serde_json::from_str(last).expect("json error");
    assert_eq!(e["error_code"], "FG-CLI-0011");
    assert!(e["detail"]
        .as_str()
        .unwrap_or_default()
        .contains("slot=personal"));
}

#[test]
fn a_renewal_lost_to_the_network_is_tried_again_on_the_next_use() {
    let s = server(|| {
        // A code this client does not know: its 503 decides (busy, retryable).
        Resp::json(
            503,
            r#"{"error_code":"FG-XYZ-9999","user_message":"x","request_id":"r"}"#,
        )
    });
    let sb = Sandbox::new();
    assert_eq!(run_setup(&sb, &s).code, 0);
    set_expiry(&sb, PAST);
    let out = sb.run(&s.mock.url, &["auth", "status"], "");
    assert_eq!(out.code, 0, "{}", out.all());
    assert!(out.stderr.contains("reason=network"), "{}", out.stderr);
    assert_eq!(sb.run(&s.mock.url, &["auth", "status"], "").code, 0);
    assert_eq!(
        s.rotates.load(Ordering::SeqCst),
        2,
        "retried on the next use"
    );
}

#[test]
fn a_token_stored_by_auth_login_is_never_renewed() {
    let s = server(renewed);
    let sb = Sandbox::new();
    assert_eq!(run_setup(&sb, &s).code, 0);
    set_expiry(&sb, PAST);
    let other = "fgp_00000000000000b1_SYNTHETICmanual00000000000000000000000000000000000004";
    assert_eq!(
        sb.run(&s.mock.url, &["auth", "login", "--with-token"], other)
            .code,
        0
    );
    assert_eq!(sb.run(&s.mock.url, &["auth", "status"], "").code, 0);
    // An environment token is not renewed either.
    let env = sb.run_env(
        &s.mock.url,
        &["auth", "status"],
        "",
        &[("GSTN_TOKEN", PERSONAL)],
    );
    assert_eq!(env.code, 0, "{}", env.all());
    assert_eq!(s.rotates.load(Ordering::SeqCst), 0);
}

#[test]
fn auth_rotate_renews_both_tokens_when_due() {
    let s = server(renewed);
    let sb = Sandbox::new();
    assert_eq!(run_setup(&sb, &s).code, 0);
    set_expiry(&sb, PAST);
    let out = sb.run(&s.mock.url, &["auth", "rotate", "--json"], "");
    assert_eq!(out.code, 0, "{}", out.all());
    let slots = out.json()["slots"].clone();
    assert_eq!(slots[0]["slot"], "personal");
    assert_eq!(slots[0]["outcome"], "rotated");
    assert_eq!(slots[1]["outcome"], "rotated");
    assert_eq!(s.rotates.load(Ordering::SeqCst), 2);
    assert!(!out.all().contains("SYNTHETIC"));
}

#[test]
fn auth_rotate_without_setup_says_so() {
    let s = server(renewed);
    let sb = Sandbox::new();
    let out = sb.run(&s.mock.url, &["auth", "rotate", "--json"], "");
    assert_ne!(out.code, 0);
    assert_eq!(out.err_json()["error_code"], "FG-CLI-0011");
    assert!(out.err_json()["detail"]
        .as_str()
        .unwrap_or_default()
        .contains("not_set_up"));
}

#[test]
fn the_token_struct_never_prints_the_secret() {
    let t = Token::parse(PERSONAL).expect("token");
    assert!(!format!("{t:?}").contains("SYNTHETIC"));
}

// ── renewal across processes ───────────────────────────────────────────

/// Two gstn processes (git's credential helper and Claude Code, say) find
/// the same token due at once: only one asks the server (a second rotation
/// of the old token would look like reuse); the other takes its result.
#[test]
fn concurrent_renewals_rotate_once() {
    let s = server(|| {
        std::thread::sleep(Duration::from_millis(400));
        renewed()
    });
    let sb = Sandbox::new();
    assert_eq!(run_setup(&sb, &s).code, 0);
    set_expiry(&sb, PAST);
    let sb = Arc::new(sb);
    let url = s.mock.url.clone();
    let threads: Vec<_> = (0..2)
        .map(|_| {
            let sb = Arc::clone(&sb);
            let url = url.clone();
            std::thread::spawn(move || {
                let cfg = config(&sb, &url);
                let r = setup::renew_if_due(
                    &cfg,
                    &test_store(&sb),
                    Slot::Personal,
                    Token::parse(PERSONAL).expect("token"),
                    setup::now_unix(),
                );
                assert!(r.problem.is_none(), "{:?}", r.problem.map(|p| p.human()));
                (r.outcome, r.token.expose().to_string())
            })
        })
        .collect();
    let mut outcomes: Vec<_> = threads
        .into_iter()
        .map(|t| t.join().expect("thread"))
        .collect();
    outcomes.sort_by_key(|(o, _)| o.as_str());
    assert_eq!(
        s.rotates.load(Ordering::SeqCst),
        1,
        "exactly one rotate call"
    );
    assert_eq!(outcomes[0].0, setup::Outcome::Rotated);
    assert_eq!(outcomes[1].0, setup::Outcome::RotatedElsewhere);
    assert!(outcomes.iter().all(|(_, t)| t == RENEWED));
    assert!(
        !sb.path().join(".renew.lock").exists(),
        "the lock is released"
    );
}

/// A renewal lock held by another process (and not stale) skips renewal this
/// time: the current token is used, the server is not asked.
#[test]
fn a_busy_renewal_lock_skips_renewal_this_time() {
    let s = server(renewed);
    let sb = Sandbox::new();
    assert_eq!(run_setup(&sb, &s).code, 0);
    set_expiry(&sb, PAST);
    std::fs::write(sb.path().join(".renew.lock"), "other").expect("lock");
    let cfg = config(&sb, &s.mock.url);
    let r = setup::renew_if_due_waiting(
        &cfg,
        &test_store(&sb),
        Slot::Personal,
        Token::parse(PERSONAL).expect("token"),
        setup::now_unix(),
        Duration::from_millis(100),
    );
    assert_eq!(r.outcome, setup::Outcome::RetryLater);
    assert!(r.problem.is_none());
    assert_eq!(r.token.expose(), PERSONAL);
    assert_eq!(s.rotates.load(Ordering::SeqCst), 0);
    assert!(
        sb.path().join(".renew.lock").exists(),
        "another's lock is kept"
    );
}

/// git asks for another host: nothing is looked up or renewed.
#[test]
fn git_credential_for_another_host_renews_nothing() {
    let s = server(renewed);
    let sb = Sandbox::new();
    assert_eq!(run_setup(&sb, &s).code, 0);
    set_expiry(&sb, PAST);
    let other = sb.run(
        &s.mock.url,
        &["auth", "git-credential", "get"],
        "protocol=https\nhost=elsewhere.example\n\n",
    );
    assert_eq!(other.code, 0, "{}", other.all());
    assert_eq!(other.stdout, "");
    assert_eq!(s.rotates.load(Ordering::SeqCst), 0);
    let u = Url::parse(&s.mock.url).expect("url");
    let ours = sb.run(
        &s.mock.url,
        &["auth", "git-credential", "get"],
        &format!(
            "protocol=http\nhost={}:{}\n\n",
            u.host_str().expect("host"),
            u.port().expect("port")
        ),
    );
    assert_eq!(ours.code, 0, "{}", ours.all());
    assert!(
        ours.stdout.contains(&format!("password={RENEWED}")),
        "renewed on use"
    );
    assert_eq!(s.rotates.load(Ordering::SeqCst), 1);
}

// ── plan 24 P5: Claude Code ────────────────────────────────────────────

fn mcp_trace(sb: &Sandbox, s: &Server) -> common::Out {
    let input = concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"get_trace_matrix","arguments":{"project_id":7}}}"#,
        "\n"
    );
    sb.run(&s.mock.url, &["mcp"], input)
}

fn trace_auth(s: &Server) -> Vec<String> {
    s.mock
        .seen()
        .into_iter()
        .filter(|r| r.target.ends_with("/specs/trace"))
        .map(|r| r.headers["authorization"].clone())
        .collect()
}

#[test]
fn mcp_uses_the_claude_code_token_and_renews_it() {
    let s = server(renewed);
    let sb = Sandbox::new();
    assert_eq!(run_setup(&sb, &s).code, 0);
    let out = mcp_trace(&sb, &s);
    assert_eq!(out.code, 0, "{}", out.all());
    assert!(out.stdout.contains(r#""isError":false"#), "{}", out.stdout);
    assert_eq!(trace_auth(&s), [format!("Bearer {AGENT}")]);
    assert_eq!(s.rotates.load(Ordering::SeqCst), 0);

    set_expiry(&sb, PAST);
    let out = mcp_trace(&sb, &s);
    assert_eq!(out.code, 0, "{}", out.all());
    assert_eq!(s.rotates.load(Ordering::SeqCst), 1);
    let rot = s
        .mock
        .seen()
        .into_iter()
        .find(|r| r.target.ends_with("/rotate"))
        .expect("rotate");
    assert_eq!(rot.headers["authorization"], format!("Bearer {AGENT}"));
    assert_eq!(trace_auth(&s)[1], format!("Bearer {RENEWED}"));
    assert_eq!(stored(&sb, &s.mock.url, Slot::Agent), RENEWED);
    assert_eq!(
        stored(&sb, &s.mock.url, Slot::Personal),
        PERSONAL,
        "only the agent token"
    );
}

/// Review P5 (HIGH): the stored Claude Code token wins over any token in
/// the environment, and is not asked about (setup made it an agent's).
#[test]
fn mcp_prefers_the_stored_claude_code_token_over_the_environment() {
    let s = server(renewed);
    let sb = Sandbox::new();
    assert_eq!(run_setup(&sb, &s).code, 0);
    let whoami = || {
        s.mock
            .seen()
            .iter()
            .filter(|r| r.target == "/api/v1/user")
            .count()
    };
    let asked = whoami();
    let input = concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"get_trace_matrix","arguments":{"project_id":7}}}"#,
        "\n"
    );
    let out = sb.run_env(
        &s.mock.url,
        &["mcp"],
        input,
        &[
            ("GSTN_TOKEN", PERSONAL),
            ("GSTN_AGENT_TOKEN", RENEWED),
            ("GSTN_MCP_ALLOW_PERSONAL", "1"),
        ],
    );
    assert_eq!(out.code, 0, "{}", out.all());
    assert_eq!(trace_auth(&s), [format!("Bearer {AGENT}")]);
    assert_eq!(whoami(), asked, "not asked about");
}

/// Plan 24 P6: after setup, `gstn doctor` finds both tokens stored and
/// accepted (the Claude Code one as an agent's), and says when they expire.
#[test]
fn doctor_after_setup_is_green() {
    let s = server(renewed);
    let sb = Sandbox::new();
    assert_eq!(run_setup(&sb, &s).code, 0);
    let o = sb.run(&s.mock.url, &["doctor", "--json"], "");
    assert_eq!(o.code, 0, "{}", o.all());
    let report = o.json();
    assert_eq!(report["ok"], true, "{report}");
    let checks = report["checks"].as_array().expect("checks");
    let status = |name: &str| {
        checks
            .iter()
            .find(|c| c["name"] == name)
            .map(|c| c["status"].as_str().unwrap_or_default().to_string())
            .unwrap_or_default()
    };
    for name in [
        "host",
        "personal_token",
        "agent_token",
        "server",
        "agent_server",
    ] {
        assert_eq!(status(name), "ok", "{name}: {report}");
    }
    let agent = checks
        .iter()
        .find(|c| c["name"] == "agent_token")
        .expect("agent");
    assert!(
        agent["detail"].as_str().unwrap_or_default().contains(FAR),
        "{agent}"
    );
    // Within 13 days of the end: a warning (renewed on the next use).
    set_expiry(&sb, PAST);
    let o = sb.run(&s.mock.url, &["doctor", "--json"], "");
    let report = o.json();
    let personal = report["checks"]
        .as_array()
        .expect("checks")
        .iter()
        .find(|c| c["name"] == "personal_token")
        .expect("personal")
        .clone();
    assert_eq!(personal["status"], "fail", "expired: {personal}");
    assert_eq!(s.rotates.load(Ordering::SeqCst), 0, "doctor never renews");
}

#[test]
fn setup_without_claude_code_prints_the_registration_command() {
    let s = server(renewed);
    let sb = Sandbox::new();
    let out = run_setup(&sb, &s);
    assert_eq!(out.code, 0, "{}", out.all());
    assert_eq!(out.json()["mcp"], "claude_not_found");
    assert!(
        out.stderr
            .contains("claude mcp add --scope user gitstation -- "),
        "{}",
        out.stderr
    );
}
