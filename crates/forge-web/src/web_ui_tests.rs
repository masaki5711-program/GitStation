//! M2 MR2 (ADR-0022 §2 / §3, ADR-0015 Amendment M2): the shell is the same
//! bytes for every path, `/-/assets/{file}` serves only embedded files, and
//! every response class carries its row of the security-header table. The
//! tests run with and without `embed-ui` (the asset-serving ones only with
//! it: `cargo nextest run -p forge-web --features embed-ui` after
//! `npm run build`).

use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use forge_errors::ErrorCode;
use http_body_util::BodyExt;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tower::ServiceExt;

use crate::app::{build, AppConfig, AppState};
use crate::context::REQUEST_ID_HEADER;
use crate::tests::{no_lookups, no_tokens};

const SHELL_CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self'; \
img-src 'self' data:; font-src 'self'; connect-src 'self'; object-src 'none'; \
base-uri 'none'; frame-ancestors 'none'; form-action 'self'";
const NONE_CSP: &str = "default-src 'none'; frame-ancestors 'none'";

struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    bytes: Vec<u8>,
}

impl Answer {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }

    fn code(&self) -> String {
        let v: Value = serde_json::from_slice(&self.bytes).expect("JSON error body");
        v["error_code"].as_str().expect("error_code").to_owned()
    }
}

fn app(config: AppConfig) -> axum::Router {
    build(
        crate::app::registry(),
        AppState::new("test", Vec::new(), no_tokens(), no_lookups()),
        config,
    )
    .expect("router")
}

async fn send_with(config: AppConfig, method: &str, uri: &str, headers: &[(&str, &str)]) -> Answer {
    let mut req = Request::builder().method(method).uri(uri);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let res = app(config)
        .oneshot(req.body(Body::empty()).expect("request"))
        .await
        .expect("infallible");
    let status = res.status();
    let headers = res.headers().clone();
    let bytes = res
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes()
        .to_vec();
    Answer {
        status,
        headers,
        bytes,
    }
}

async fn get(uri: &str) -> Answer {
    send_with(AppConfig::default(), "GET", uri, &[]).await
}

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn without_request_id(h: &HeaderMap) -> Vec<(String, Vec<u8>)> {
    let mut v: Vec<_> = h
        .iter()
        .filter(|(k, _)| *k != REQUEST_ID_HEADER)
        .map(|(k, v)| (k.as_str().to_owned(), v.as_bytes().to_vec()))
        .collect();
    v.sort();
    v
}

/// The common row of the table (every class but Smart HTTP).
fn assert_common(a: &Answer, what: &str) {
    assert_eq!(
        a.header("x-content-type-options"),
        Some("nosniff"),
        "{what}"
    );
    assert_eq!(a.header("referrer-policy"), Some("same-origin"), "{what}");
    assert_eq!(
        a.header("cross-origin-opener-policy"),
        Some("same-origin"),
        "{what}"
    );
    assert_eq!(
        a.header("permissions-policy"),
        Some("camera=(), microphone=(), geolocation=(), usb=(), payment=()"),
        "{what}"
    );
    assert_eq!(
        a.header("strict-transport-security"),
        None,
        "{what}: HSTS is off by default"
    );
}

// ── the shell ────────────────────────────────────────────────────────────

const SHELL_PATHS: &[&str] = &[
    // The site root is the home page (2026-11-02 rehearsal: it was a 404).
    "/",
    "/acme",
    "/acme/platform/forge-web",
    "/does/not/exist",
    "/acme/x/-/blob/main/src/%E3%81%82.rs",
    "/acme/x/-/tree/main",
    "/acme/x/-/settings",
    "/acme/-/members",
    "/-/projects/42",
    "/-/projects/42/-/commits/main",
    // The CI pipeline screens (plan 14 M4).
    "/acme/x/-/pipelines",
    "/acme/x/-/pipelines/12",
    // The deployment screens (plan 19 L5-6).
    "/acme/x/-/deployments",
    "/acme/x/-/deployments/12",
    // The AI asset releases screen (plan 17 P17-7b).
    "/acme/x/-/deployments/releases",
    // The webhook screens (M3 I2): a reload was a 404.
    "/acme/x/-/webhooks",
    "/acme/x/-/webhooks/3/deliveries",
    // The simple editor (E2): an existing file and a new one in a folder.
    // Connecting a PC (plan 24 P3): the loopback consent gstn opens (with
    // its query) and the device-code entry.
    "/-/connect?redirect_port=51234&state=st-1&code_challenge=E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM&client_name=laptop-07",
    "/-/connect/device",
    "/-/connect/device?user_code=BCDF-GHJK",
    "/acme/x/-/edit/main/docs/spec.md",
    "/acme/x/-/new/main/docs",
    // The act-as confirmation popup (U3): the same shell for everyone.
    "/-/confirm/projects/42/merge-requests/7",
    // The binding confirmation popup (X3).
    "/-/confirm/projects/42/integration-bindings",
    // The in-app notifications page (U4).
    "/-/notifications",
    // The "My work" sidebar pages (plan 15 MR 1).
    "/-/projects",
    "/-/groups",
    // The caller's merge requests (plan 15 MR 7).
    "/-/merge-requests",
    // The caller's activity (plan 15 MR 9).
    "/-/activity",
    // The portal menu's administrator link (ADR-0021 amendment 2026-11-24).
    "/-/admin",
    // The search results (plan 20 K5).
    "/-/search",
    // The caller's notes (plan 20 N2).
    "/-/notes",
    // The agent marketplace and one part (plan 16 A8).
    "/-/marketplace",
    "/-/marketplace/review-skill",
    // The gstn download page (ADR-0042 amendment 2026-12-07).
    "/-/cli",
    // Writing a part in the browser (plan 16 §11.2 P1).
    "/-/marketplace/-/author",
    // The builder and the caller's models (plan 16 §11.4 P3).
    "/-/marketplace/-/builder",
    "/-/marketplace/-/models",
];

#[tokio::test]
async fn the_shell_is_byte_identical_for_every_path_by_hash() {
    let expected = sha256(crate::ui::shell_html());
    let first = get(SHELL_PATHS[0]).await;
    for path in SHELL_PATHS {
        for (method, query) in [("GET", ""), ("GET", "?tab=1&x=%3Cscript%3E")] {
            let a = send_with(
                AppConfig::default(),
                method,
                &format!("{path}{query}"),
                &[("accept-language", "en"), ("cookie", "a=b")],
            )
            .await;
            assert_eq!(a.status, StatusCode::OK, "{path}");
            assert_eq!(sha256(&a.bytes), expected, "{path}{query}");
            assert_eq!(
                without_request_id(&a.headers),
                without_request_id(&first.headers),
                "{path}{query}: headers differ"
            );
        }
    }
    assert_eq!(
        first.header("content-type"),
        Some("text/html; charset=utf-8")
    );
    assert_eq!(first.header("cache-control"), Some("no-cache"));
    assert_eq!(first.header("content-security-policy"), Some(SHELL_CSP));
    assert_eq!(first.header("cross-origin-resource-policy"), None);
    assert_common(&first, "shell");
}

// ── every client page has a server shell route ───────────────────────────
//
// Twice a client page shipped without its server WebShell route, so a reload
// or a pasted link answered 404 (`/-/projects`, `/-/groups`;
// `/{project}/-/webhooks`). This gate reads the SPA's own route tables at
// test time and asks the product router for each of them.

/// The SPA's top-level routes (`<Route path="…">`).
const APP_ROUTES: &str = "web/src/App.tsx";
/// The project screen words (`const SCREEN_WORDS = [ … ]`).
const PROJECT_VIEWS: &str = "web/src/pages/repo/RepoViews.tsx";
/// The group / user screen words (`word === '…'`).
const NAMESPACE_VIEWS: &str = "web/src/pages/Namespace.tsx";

/// Screen words the SPA routes that the server does not serve its shell for
/// yet: `("project:<word>" | "namespace:<word>", reason)`. An entry the
/// server serves fails the gate (remove it then).
const CLIENT_ONLY: &[(&str, &str)] = &[];

/// A web source file, read relative to this crate (`Git/web/src/…`).
fn web_source(rel: &str) -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(rel);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("cannot read {} ({e})", path.display()))
}

/// Every literal between `open` and the next `close` in `text`.
fn literals_after<'a>(text: &'a str, open: &str, close: char) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find(open) {
        rest = &rest[at + open.len()..];
        let Some(end) = rest.find(close) else { break };
        out.push(&rest[..end]);
        rest = &rest[end + close.len_utf8()..];
    }
    out
}

/// The SPA's top-level page URLs, a sample per pattern (`:param` → `1`, a
/// trailing `/*` dropped). The catch-alls (`*`, `-/*`) are not pages.
fn client_top_level_urls() -> Vec<String> {
    let src = web_source(APP_ROUTES);
    let patterns = literals_after(&src, "path=\"", '"');
    assert!(
        patterns.contains(&"-/projects"),
        "{APP_ROUTES}: no `path=\"…\"` routes found - has the router moved? Update this gate."
    );
    patterns
        .into_iter()
        .filter(|p| *p != "*" && *p != "-/*")
        .map(|p| {
            let p = p.strip_suffix("/*").unwrap_or(p);
            let segments: Vec<&str> = p
                .split('/')
                .map(|s| if s.starts_with(':') { "1" } else { s })
                .collect();
            format!("/{}", segments.join("/"))
        })
        .collect()
}

/// The words of `const SCREEN_WORDS = [ … ]` in the project views.
fn client_project_words() -> Vec<String> {
    let src = web_source(PROJECT_VIEWS);
    let start = src.find("const SCREEN_WORDS = [").unwrap_or_else(|| {
        panic!("{PROJECT_VIEWS}: no `const SCREEN_WORDS = [` - update this gate")
    });
    let list = &src[start..];
    let end = list
        .find(']')
        .unwrap_or_else(|| panic!("{PROJECT_VIEWS}: SCREEN_WORDS does not close"));
    literals_after(&list[..end], "'", '\'')
        .into_iter()
        .map(str::to_owned)
        .collect()
}

/// The words a group or a user namespace routes (`word === '…'`).
fn client_namespace_words() -> Vec<String> {
    let src = web_source(NAMESPACE_VIEWS);
    let mut words: Vec<String> = literals_after(&src, "word === '", '\'')
        .into_iter()
        .map(str::to_owned)
        .collect();
    words.sort();
    words.dedup();
    words
}

/// Whether the product router answers `uri` with the shell's bytes.
async fn serves_shell(uri: &str) -> bool {
    let a = get(uri).await;
    a.status == StatusCode::OK && sha256(&a.bytes) == sha256(crate::ui::shell_html())
}

/// Whether `word` is in the server's `list` and `uri` answers the shell.
async fn word_served(word: &str, list: &[forge_core::web_path::RouteWord], uri: &str) -> bool {
    let listed = forge_core::web_path::RouteWord::parse(word).is_some_and(|w| list.contains(&w));
    listed && serves_shell(uri).await
}

#[tokio::test]
async fn every_client_page_url_is_served_by_the_server_shell() {
    use crate::app::{GROUP_SHELL_WORDS, PROJECT_SHELL_WORDS};
    let mut missing = Vec::new();
    let mut served_allowlisted = Vec::new();
    let allowlisted = |key: &str| CLIENT_ONLY.iter().any(|(k, _)| *k == key);

    for url in client_top_level_urls() {
        if !serves_shell(&url).await {
            missing.push(format!(
                "{url} (from {APP_ROUTES}): register a WebShell route for it in \
                 crates/forge-web/src/app.rs (next to MY_MERGE_REQUESTS_PAGE) and add it \
                 to SHELL_PATHS in crates/forge-web/src/web_ui_tests.rs"
            ));
        }
    }
    for word in client_project_words() {
        let key = format!("project:{word}");
        let uri = format!("/acme/x/-/{word}");
        let served = word_served(&word, PROJECT_SHELL_WORDS, &uri).await;
        match (served, allowlisted(&key)) {
            (true, true) => served_allowlisted.push(key),
            (false, false) => missing.push(format!(
                "{uri} (screen word `{word}` in {PROJECT_VIEWS}): add it to \
                 PROJECT_SHELL_WORDS in crates/forge-web/src/app.rs (and to RouteWord / \
                 RouteWord::ALL in crates/forge-core/src/web_path.rs if it is new), or \
                 list `{key}` in CLIENT_ONLY with a reason"
            )),
            _ => {}
        }
    }
    for word in client_namespace_words() {
        let key = format!("namespace:{word}");
        let uri = format!("/acme/-/{word}");
        let served = word_served(&word, GROUP_SHELL_WORDS, &uri).await;
        match (served, allowlisted(&key)) {
            (true, true) => served_allowlisted.push(key),
            (false, false) => missing.push(format!(
                "{uri} (namespace word `{word}` in {NAMESPACE_VIEWS}): add it to \
                 GROUP_SHELL_WORDS in crates/forge-web/src/app.rs (and to RouteWord in \
                 crates/forge-core/src/web_path.rs if it is new), or list `{key}` in \
                 CLIENT_ONLY with a reason"
            )),
            _ => {}
        }
    }
    assert!(
        missing.is_empty(),
        "client pages without a server shell route (a reload or a pasted link would \
         answer 404):\n{}",
        missing.join("\n")
    );
    assert!(
        served_allowlisted.is_empty(),
        "CLIENT_ONLY entries the server now serves - remove them from CLIENT_ONLY in \
         crates/forge-web/src/web_ui_tests.rs: {served_allowlisted:?}"
    );
}

/// The gate's parsers find what the SPA routes today (a parser that finds
/// nothing would pass everything).
#[test]
fn the_shell_route_gate_reads_the_spa_route_tables() {
    let top = client_top_level_urls();
    for url in [
        "/-/projects",
        "/-/groups",
        "/-/merge-requests",
        "/-/activity",
        "/-/search",
        "/-/notes",
        "/-/marketplace",
        "/-/marketplace/1",
        "/-/notifications",
        "/-/projects/1",
        "/-/confirm/projects/1/merge-requests/1",
    ] {
        assert!(top.iter().any(|u| u == url), "{url} not in {top:?}");
    }
    assert!(!top.iter().any(|u| u == "/*" || u == "/-"), "{top:?}");
    let project = client_project_words();
    for word in ["tree", "blob", "tags", "pulls", "settings", "documents"] {
        assert!(
            project.iter().any(|w| w == word),
            "{word} not in {project:?}"
        );
    }
    assert_eq!(client_namespace_words(), ["members", "settings"]);
}

/// ADR-0025 §5.4: the confirmation popup cannot be framed - `frame-ancestors
/// 'none'` (modern) and `X-Frame-Options: DENY` (old browsers), on the page
/// itself, on HEAD, with a state in the query, and on every other class but
/// raw and Smart HTTP.
#[tokio::test]
async fn the_act_as_confirmation_page_cannot_be_framed() {
    let page = "/-/confirm/projects/42/merge-requests/7";
    let binding = "/-/confirm/projects/42/integration-bindings";
    for (page, method, query) in [
        (page, "GET", ""),
        (page, "HEAD", ""),
        (page, "GET", "?intent=approve&sha=abc&integration=3&state=s"),
        (binding, "GET", ""),
        (binding, "HEAD", ""),
        (
            binding,
            "GET",
            "?intent=binding_set&integration=3&kanflow_project_id=KF-1&resolves_work_items=false&state=s",
        ),
    ] {
        let a = send_with(AppConfig::default(), method, &format!("{page}{query}"), &[]).await;
        assert_eq!(a.status, StatusCode::OK, "{method} {query}");
        assert_eq!(a.header("x-frame-options"), Some("DENY"), "{method}");
        let csp = a.header("content-security-policy").expect("csp");
        assert!(csp.contains("frame-ancestors 'none'"), "{csp}");
        assert_eq!(
            a.header("cross-origin-opener-policy"),
            Some("same-origin"),
            "{method}"
        );
        assert_eq!(a.header("cache-control"), Some("no-cache"), "{method}");
    }
    // The same bytes as every shell path (the page decides nothing).
    let a = get(page).await;
    assert_eq!(sha256(&a.bytes), sha256(crate::ui::shell_html()));
    // Unframable everywhere else the policy applies, even on an error.
    for uri in [
        "/acme",
        "/api/v1/projects",
        "/healthz",
        "/-/unknown",
        "/-/assets/x.js",
    ] {
        let a = get(uri).await;
        assert_eq!(a.header("x-frame-options"), Some("DENY"), "{uri}");
    }
}

/// ADR-0025 §2 (review 2026-11-09, authz MEDIUM): a public route (the
/// shell, the assets, liveness / readiness, the sign-in, the back-channel
/// logout) never acts for a person, and the act-as headers are refused
/// there — never silently ignored. `FG-AUTH-0003 reason=act_as_not_allowed`
/// (the refusal of every route outside the allowlist), before the route
/// runs: never the shell's bytes.
#[tokio::test]
async fn public_routes_refuse_act_as_headers_instead_of_ignoring_them() {
    let assertion = format!("fga_{}_{}", "0".repeat(16), "1".repeat(64));
    let shell = sha256(crate::ui::shell_html());
    let mut uris: Vec<(&str, String)> = SHELL_PATHS
        .iter()
        .flat_map(|p| [("GET", (*p).to_owned()), ("HEAD", (*p).to_owned())])
        .collect();
    for uri in [
        "/-/assets/index-0000.js",
        "/healthz",
        "/readyz",
        "/-/auth/login",
        "/-/auth/callback?code=x&state=y",
    ] {
        uris.push(("GET", uri.to_owned()));
    }
    uris.push(("POST", "/-/auth/backchannel-logout".to_owned()));
    for headers in [
        vec![("forge-act-as", "user:1")],
        vec![("forge-assertion", assertion.as_str())],
        vec![
            ("forge-act-as", "employee:E-1"),
            ("forge-assertion", &assertion),
        ],
        // Malformed or doubled: refused the same way, nothing parsed.
        vec![("forge-act-as", "user:a@b"), ("forge-act-as", "user:2")],
    ] {
        for (method, uri) in &uris {
            let a = send_with(AppConfig::default(), method, uri, &headers).await;
            assert_eq!(
                a.status,
                StatusCode::FORBIDDEN,
                "{method} {uri} {headers:?}"
            );
            if *method != "HEAD" {
                assert_eq!(a.code(), "FG-AUTH-0003", "{method} {uri}");
                assert_ne!(sha256(&a.bytes), shell, "{method} {uri}: never the shell");
            }
            // The refusal still carries its class's security headers.
            assert_common(&a, uri);
        }
    }
    // Without the headers the same public routes answer as before (the
    // shell tests above stay meaningful: they send none).
    assert_eq!(get("/healthz").await.status, StatusCode::OK);
    assert_eq!(sha256(&get("/acme").await.bytes), shell);
}

#[cfg(not(feature = "embed-ui"))]
#[tokio::test]
async fn without_embed_ui_the_shell_is_the_placeholder() {
    let a = get("/acme").await;
    assert_eq!(a.bytes, crate::ui::PLACEHOLDER_HTML.as_bytes());
    assert_eq!(crate::ui::status(), crate::ui::UiStatus::Placeholder);
}

#[cfg(feature = "embed-ui")]
#[tokio::test]
async fn with_embed_ui_the_shell_is_the_built_index_html() {
    let a = get("/acme").await;
    let built = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../web/dist/index.html"
    ))
    .expect("web/dist/index.html");
    assert_eq!(sha256(&a.bytes), sha256(&built));
    let html = String::from_utf8(a.bytes).expect("utf-8");
    // No inline script or style: the CSP allows 'self' only.
    assert!(!html.contains("<script>"), "{html}");
    assert!(!html.contains("<style"), "{html}");
    assert!(html.contains("src=\"/-/assets/"), "{html}");
}

// ── assets ───────────────────────────────────────────────────────────────

#[tokio::test]
async fn an_unknown_asset_is_fg_web_0001_with_the_strict_policy_never_the_shell() {
    for (method, uri) in [
        ("GET", "/-/assets/index-0000.js"),
        ("GET", "/-/assets/index.html"),
        ("GET", "/-/assets/missing.js.br"),
        ("GET", "/-/assets/missing.exe"),
        ("HEAD", "/-/assets/index-0000.js"),
        ("GET", "/-/assets"),
        ("GET", "/-/assets/brand/icon.svg"),
        ("GET", "/-/assets/%2e%2e"),
        ("POST", "/-/assets/index-0000.js"),
    ] {
        let a = send_with(AppConfig::default(), method, uri, &[]).await;
        assert_eq!(a.status, StatusCode::NOT_FOUND, "{method} {uri}");
        if method != "HEAD" {
            assert_eq!(a.code(), ErrorCode::RouteNotFound.id(), "{method} {uri}");
        }
        assert_ne!(a.bytes, crate::ui::shell_html(), "{uri}");
        assert_eq!(a.header("content-security-policy"), Some(NONE_CSP), "{uri}");
        assert_eq!(
            a.header("cache-control"),
            Some("no-store"),
            "{uri}: an error is never cached (least of all for a year)"
        );
        assert_common(&a, uri);
    }
}

#[cfg(feature = "embed-ui")]
mod embedded {
    use super::*;

    /// Every file of the build (originals only).
    fn built_assets() -> Vec<String> {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../web/dist");
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .expect("web/dist")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .filter(|n| n != "index.html" && !n.ends_with(".br") && !n.ends_with(".gz"))
            .collect();
        names.sort();
        names
    }

    fn on_disk(name: &str) -> Option<Vec<u8>> {
        std::fs::read(format!(
            "{}/../../web/dist/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .ok()
    }

    #[tokio::test]
    async fn every_built_asset_is_served_immutable_with_its_type_and_policy() {
        let names = built_assets();
        assert!(names.iter().any(|n| n.ends_with(".js")), "{names:?}");
        for name in &names {
            let a = get(&format!("/-/assets/{name}")).await;
            assert_eq!(a.status, StatusCode::OK, "{name}");
            assert_eq!(
                Some(a.bytes.clone()),
                on_disk(name),
                "{name}: identity bytes"
            );
            assert_eq!(a.header("content-encoding"), None, "{name}");
            assert_eq!(
                a.header("cache-control"),
                Some(crate::routes::assets::CACHE_IMMUTABLE),
                "{name}"
            );
            assert_eq!(a.header("vary"), Some("Accept-Encoding"), "{name}");
            assert_eq!(
                a.header("content-security-policy"),
                Some(SHELL_CSP),
                "{name}"
            );
            assert_eq!(
                a.header("cross-origin-resource-policy"),
                Some("same-origin"),
                "{name}"
            );
            let ext = name.rsplit_once('.').map(|(_, e)| e).expect("extension");
            let expected = crate::ui::EXTENSIONS
                .iter()
                .find(|(e, _)| *e == ext)
                .map(|(_, t)| *t);
            assert_eq!(a.header("content-type"), expected, "{name}");
            assert_common(&a, name);
        }
    }

    #[tokio::test]
    async fn precompressed_variants_follow_accept_encoding() {
        let name = built_assets()
            .into_iter()
            .find(|n| n.ends_with(".js"))
            .expect("a script");
        let uri = format!("/-/assets/{name}");
        let br = on_disk(&format!("{name}.br")).expect("the build writes .br");
        let gz = on_disk(&format!("{name}.gz")).expect("the build writes .gz");
        for (accept, encoding, bytes) in [
            ("gzip, deflate, br", Some("br"), &br),
            ("br;q=0, gzip", Some("gzip"), &gz),
            ("gzip", Some("gzip"), &gz),
        ] {
            let a = send_with(
                AppConfig::default(),
                "GET",
                &uri,
                &[("accept-encoding", accept)],
            )
            .await;
            assert_eq!(a.status, StatusCode::OK, "{accept}");
            assert_eq!(a.header("content-encoding"), encoding, "{accept}");
            assert_eq!(&a.bytes, bytes, "{accept}");
            assert_eq!(a.header("vary"), Some("Accept-Encoding"), "{accept}");
        }
        let plain = send_with(
            AppConfig::default(),
            "GET",
            &uri,
            &[("accept-encoding", "identity")],
        )
        .await;
        assert_eq!(plain.header("content-encoding"), None);
        assert_eq!(Some(plain.bytes), on_disk(&name));
        let head = send_with(AppConfig::default(), "HEAD", &uri, &[]).await;
        assert_eq!(head.status, StatusCode::OK);
        assert!(head.bytes.is_empty());
    }
}

// ── the other classes ────────────────────────────────────────────────────

#[tokio::test]
async fn api_answers_carry_the_api_policy_and_no_store() {
    // Unauthenticated (401) and unknown API paths (404) alike.
    for uri in ["/api/v1/projects", "/api/v1/user", "/api/v1/nothing-here"] {
        let a = get(uri).await;
        assert!(a.status.is_client_error(), "{uri}: {}", a.status);
        assert_eq!(a.header("content-security-policy"), Some(NONE_CSP), "{uri}");
        assert_eq!(
            a.header("cache-control"),
            Some("private, no-store"),
            "{uri}"
        );
        assert_eq!(a.header("vary"), Some("Authorization, Cookie"), "{uri}");
        assert_eq!(a.header("cross-origin-resource-policy"), None, "{uri}");
        assert_common(&a, uri);
    }
}

#[tokio::test]
async fn raw_and_archive_paths_are_sandboxed_even_before_they_are_routed() {
    for uri in ["/acme/x/-/raw/main/a.html", "/acme/x/-/archive/main.zip"] {
        let a = get(uri).await;
        assert_eq!(
            a.header("content-security-policy"),
            Some("sandbox; default-src 'none'"),
            "{uri}"
        );
        assert_eq!(
            a.header("cross-origin-resource-policy"),
            Some("same-origin"),
            "{uri}"
        );
        assert_common(&a, uri);
    }
}

#[tokio::test]
async fn login_paths_are_never_stored() {
    let a = get("/-/auth/login").await;
    assert_eq!(a.header("content-security-policy"), Some(NONE_CSP));
    assert_eq!(a.header("cache-control"), Some("no-store"));
    assert_common(&a, "/-/auth/login");
}

#[tokio::test]
async fn health_and_other_answers_get_the_strict_policy() {
    for uri in ["/healthz", "/-/unknown", "/acme/x/-/nothing"] {
        let a = get(uri).await;
        assert_eq!(a.header("content-security-policy"), Some(NONE_CSP), "{uri}");
        assert_eq!(a.header("cache-control"), Some("no-store"), "{uri}");
        assert_common(&a, uri);
    }
}

#[tokio::test]
async fn smart_http_answers_are_left_as_they_were() {
    let a = get("/acme/x.git/info/refs?service=git-upload-pack").await;
    assert_eq!(a.status, StatusCode::UNAUTHORIZED);
    for name in [
        "content-security-policy",
        "referrer-policy",
        "cross-origin-opener-policy",
        "permissions-policy",
        "cross-origin-resource-policy",
    ] {
        assert_eq!(a.header(name), None, "{name}");
    }
}

#[tokio::test]
async fn hsts_is_sent_everywhere_but_git_when_configured() {
    let config = AppConfig {
        hsts: Some(Duration::from_secs(15_552_000)),
        ..AppConfig::default()
    };
    for uri in ["/acme", "/api/v1/projects", "/healthz", "/-/assets/x.js"] {
        let a = send_with(config, "GET", uri, &[]).await;
        assert_eq!(
            a.header("strict-transport-security"),
            Some("max-age=15552000"),
            "{uri}"
        );
    }
    let git = send_with(
        config,
        "GET",
        "/acme/x.git/info/refs?service=git-upload-pack",
        &[],
    )
    .await;
    assert_eq!(git.header("strict-transport-security"), None);
}

/// The bug of 2026-11-11: a failed browser navigation of the sign-in flow
/// showed the raw JSON body, error code included. A navigation to
/// `/-/auth/login`, `/-/auth/callback` or `POST /-/auth/logout` that
/// fails gets an HTML page with the localized `user_message`, the request
/// id and the next step — never the code — under the auth class's
/// headers; the callback's refusal still clears the state cookie.
#[tokio::test]
async fn failed_sign_in_navigations_are_a_page_without_the_error_code() {
    // A real navigation always carries `Sec-Fetch-Site` with the mode.
    let fetch_metadata: &[(&str, &str)] = &[
        ("sec-fetch-site", "same-origin"),
        ("sec-fetch-mode", "navigate"),
        ("sec-fetch-dest", "document"),
        ("accept-language", "en"),
    ];
    let accept_only: &[(&str, &str)] = &[
        ("accept", "text/html,application/xhtml+xml,*/*;q=0.8"),
        ("accept-language", "en"),
    ];
    let cases: [(&str, &str, ErrorCode, StatusCode); 3] = [
        (
            "GET",
            "/-/auth/login?next=%2Facme",
            ErrorCode::LoginNotConfigured,
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            "GET",
            "/-/auth/callback?code=x&state=y",
            ErrorCode::LoginNotConfigured,
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        // The logout form without `Origin` (or a session): refused before
        // the route by the browser check.
        (
            "POST",
            "/-/auth/logout",
            ErrorCode::CsrfRejected,
            StatusCode::FORBIDDEN,
        ),
    ];
    for headers in [fetch_metadata, accept_only] {
        for (method, uri, code, status) in cases {
            // Without fetch metadata or `Origin` the browser check does not
            // apply: the logout without a session is the guard's 401.
            let (code, status) = if method == "POST" && headers == accept_only {
                (ErrorCode::Unauthenticated, StatusCode::UNAUTHORIZED)
            } else {
                (code, status)
            };
            let a = send_with(AppConfig::default(), method, uri, headers).await;
            assert_eq!(a.status, status, "{method} {uri}");
            assert_eq!(
                a.header("content-type"),
                Some("text/html; charset=utf-8"),
                "{method} {uri}"
            );
            let html = String::from_utf8(a.bytes.clone()).expect("utf-8");
            let message = forge_errors::ForgeError::new(code).user_message(forge_errors::Lang::En);
            assert!(html.contains(message), "{uri}: {html}");
            let request_id = a.header("x-request-id").expect("request id");
            assert!(
                html.contains(&format!("Request ID: <code>{request_id}</code>")),
                "{uri}: {html}"
            );
            assert!(html.contains("href=\"/-/auth/login\""), "{uri}");
            assert!(!html.contains("FG-"), "{uri}: no error code: {html}");
            assert!(!html.contains("error_code"), "{uri}");
            assert_eq!(a.header("content-security-policy"), Some(NONE_CSP), "{uri}");
            assert_eq!(a.header("cache-control"), Some("no-store"), "{uri}");
            assert_eq!(a.header("vary"), Some("Sec-Fetch-Mode, Accept"), "{uri}");
            assert_eq!(
                a.header("content-length").map(str::to_owned),
                Some(a.bytes.len().to_string()),
                "{uri}"
            );
            assert_common(&a, uri);
            if uri.starts_with("/-/auth/callback") {
                assert!(
                    a.headers.get_all("set-cookie").iter().any(|c| c
                        .to_str()
                        .is_ok_and(|c| c.starts_with("__Host-gstn_oidc=;"))),
                    "the state cookie is still cleared"
                );
            }
        }
    }
}

/// The same failures stay JSON for everything that is not a browser
/// navigation (the SPA's fetch, an API client) and on the back-channel
/// logout (server to server) even when it accepts HTML.
#[tokio::test]
async fn sign_in_failures_stay_json_for_non_navigations() {
    for (method, uri, headers) in [
        ("GET", "/-/auth/login", vec![]),
        ("GET", "/-/auth/login", vec![("sec-fetch-mode", "cors")]),
        (
            "GET",
            "/-/auth/callback?code=x&state=y",
            vec![("sec-fetch-mode", "cors"), ("accept", "text/html")],
        ),
        (
            "GET",
            "/-/auth/callback?code=x&state=y",
            vec![("accept", "application/json")],
        ),
        (
            "POST",
            "/-/auth/backchannel-logout",
            vec![("accept", "text/html")],
        ),
    ] {
        let a = send_with(AppConfig::default(), method, uri, &headers).await;
        assert_eq!(
            a.header("content-type"),
            Some("application/json"),
            "{method} {uri} {headers:?}"
        );
        assert!(a.code().starts_with("FG-"), "{uri}");
        // The JSON of a page path names what the answer depends on too.
        let vary = (uri != "/-/auth/backchannel-logout").then_some("Sec-Fetch-Mode, Accept");
        assert_eq!(a.header("vary"), vary, "{method} {uri}");
    }
}

/// Only the three browser paths get the page: any other `/-/auth/…` path
/// stays JSON for a navigation too (an allowlist, not a prefix).
#[tokio::test]
async fn other_auth_paths_stay_json_for_navigations() {
    for (method, uri) in [
        ("GET", "/-/auth/other"),
        ("GET", "/-/auth/login/extra"),
        ("POST", "/-/auth/backchannel-logout"),
    ] {
        let a = send_with(
            AppConfig::default(),
            method,
            uri,
            &[("sec-fetch-mode", "navigate"), ("accept", "text/html")],
        )
        .await;
        assert_eq!(
            a.header("content-type"),
            Some("application/json"),
            "{method} {uri}"
        );
        assert!(a.code().starts_with("FG-"), "{method} {uri}");
        assert_eq!(a.header("vary"), None, "{method} {uri}");
    }
}

/// A failed browser navigation outside the sign-in flow is unchanged (the
/// API keeps its JSON contract).
#[tokio::test]
async fn api_navigation_failures_stay_json() {
    let a = send_with(
        AppConfig::default(),
        "GET",
        "/api/v1/user",
        &[("sec-fetch-mode", "navigate")],
    )
    .await;
    assert_eq!(a.header("content-type"), Some("application/json"));
    assert!(a.code().starts_with("FG-"));
}

/// `web.allow_insecure_http` (a plain-HTTP trial server): the session
/// cookie is read under its port-qualified plain name only (not another
/// port's, not the `__Host-` one); without the setting nothing changes.
#[tokio::test]
async fn plain_http_cookies_are_translated_only_when_enabled() {
    let plain = AppConfig {
        plain_http_port: Some(3306),
        ..AppConfig::default()
    };
    let unprefixed = [("cookie", "gstn_3306_session=gss_x_y")];
    let other_port = [("cookie", "gstn_8080_session=gss_x_y")];
    let prefixed = [("cookie", "__Host-gstn_session=gss_x_y")];
    // Enabled: the unprefixed cookie reaches the session authentication
    // (this app has no session store: FG-SYS-0001 sessions_unconfigured).
    let read = send_with(plain, "GET", "/api/v1/session", &unprefixed).await;
    assert_eq!(read.code(), ErrorCode::Internal.id(), "{:?}", read.status);
    // Disabled, the same request carries no credential; the prefixed
    // cookie is the credential again.
    let anonymous = send_with(AppConfig::default(), "GET", "/api/v1/session", &unprefixed).await;
    assert_ne!(anonymous.status, read.status);
    let secure = send_with(AppConfig::default(), "GET", "/api/v1/session", &prefixed).await;
    assert_eq!(secure.code(), ErrorCode::Internal.id());
    // Enabled, a `__Host-` cookie is dropped: anonymous.
    let dropped = send_with(plain, "GET", "/api/v1/session", &prefixed).await;
    assert_eq!(dropped.status, anonymous.status);
    // Another port's cookie on the same host is not ours.
    let foreign = send_with(plain, "GET", "/api/v1/session", &other_port).await;
    assert_eq!(foreign.status, anonymous.status);
}
