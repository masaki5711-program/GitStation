//! `gstn setup` (plan 24 P4, ADR-0044): connect this PC once, then renew its
//! tokens on use.
//!
//! - **Browser (the main way)**: listen on `127.0.0.1:<ephemeral port>`, make
//!   a PKCE S256 verifier and a random `state`, open
//!   `/-/connect?redirect_port&state&code_challenge&client_name`, wait for
//!   `GET /callback?code&state` (or `error=access_denied`), check the state,
//!   and exchange the code with the verifier once.
//! - **Device code (RFC 8628)**: with `--device-code`, or when no browser can
//!   be opened: show the code and the address, poll at the server's interval
//!   (`slow_down` widens it).
//! - Both tokens (gstn / git, and Claude Code) go to the OS credential store
//!   (`<host>` and `<host>#agent`); `devices.toml` beside `config.toml` keeps
//!   only the non-secret expiry and ids that the renewal needs.
//! - **Renewal on use**: a PC token with fewer than 13 days left is replaced
//!   (`POST /api/v1/user/device-token/rotate`; the server renews from 14 days,
//!   the day between is the PC clock's margin). A network failure is retried
//!   on the next use; `already_replaced` and the other final refusals stop the
//!   retries and ask for `gstn setup` again (ADR-0044 Risks).

use crate::config::Config;
use crate::error::{sanitize, ClientError, Result};
use crate::http::{ApiClient, Method};
use crate::store::{Token, TokenStore};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use forge_errors::ErrorCode;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use url::Url;
use zeroize::Zeroizing;

/// How long the browser has to come back (the server's code lives 5 minutes).
pub const CALLBACK_TIMEOUT: Duration = Duration::from_secs(300);
/// Renew when fewer than this many seconds are left (13 days: the server
/// renews from 14, ADR-0044 §5).
pub const ROTATE_WHEN_LEFT_SECS: u64 = 13 * 24 * 3600;
/// The credential-store key suffix of the Claude Code token.
pub const AGENT_KEY_SUFFIX: &str = "#agent";
pub const CONNECT_PATH: &str = "/-/connect";
pub const START_PATH: &str = "/api/v1/device-connections";
pub const TOKEN_PATH: &str = "/api/v1/device-connections/token";
pub const ROTATE_PATH: &str = "/api/v1/user/device-token/rotate";
const META_FILE: &str = "devices.toml";
const MAX_REQUEST_HEAD: usize = 8192;
/// The longest one local connection may take to send its request.
const MAX_CONNECTION_TIME: Duration = Duration::from_secs(5);
/// How long a renewal waits for another gstn's renewal to finish.
pub const RENEW_LOCK_WAIT: Duration = Duration::from_secs(10);
const RENEW_LOCK_FILE: &str = ".renew.lock";
const MAX_CLIENT_NAME: usize = 80;
/// The longest a poll waits after a refusal to serve (429, network).
const MAX_POLL_INTERVAL: u64 = 60;

fn fail(reason: &str, flow: &str) -> ClientError {
    ClientError::local(
        ErrorCode::CliSetupFailed,
        format!("reason={reason} flow={flow}"),
    )
}

fn malformed(reason: &str) -> ClientError {
    ClientError::local(ErrorCode::CliResponseInvalid, format!("reason={reason}"))
}

// ── PKCE and state ─────────────────────────────────────────────────────

fn random_b64(bytes: usize) -> Result<Zeroizing<String>> {
    let mut buf = Zeroizing::new(vec![0u8; bytes]);
    getrandom::getrandom(&mut buf).map_err(|_| fail("rng_unavailable", "loopback"))?;
    Ok(Zeroizing::new(URL_SAFE_NO_PAD.encode(&*buf)))
}

/// A PKCE pair (RFC 7636, S256 only).
pub struct Pkce {
    /// 43 characters of base64url (256 bits). Sent only in the exchange.
    pub verifier: Zeroizing<String>,
    /// `BASE64URL(SHA-256(verifier))`, 43 characters.
    pub challenge: String,
}

impl Pkce {
    pub fn generate() -> Result<Self> {
        Ok(Self::from_verifier(random_b64(32)?))
    }

    pub fn from_verifier(verifier: Zeroizing<String>) -> Self {
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        Self {
            verifier,
            challenge,
        }
    }
}

/// A random `state` (32 characters of base64url, 192 bits).
pub fn new_state() -> Result<String> {
    Ok(random_b64(24)?.to_string())
}

/// The PC's name shown on the consent page: `--name`, else the computer's
/// name, else `gstn`. Control characters are refused (`--name`) or dropped.
pub fn client_name(env: &dyn Fn(&str) -> Option<String>, over: Option<&str>) -> Result<String> {
    if let Some(n) = over {
        let n = n.trim();
        if n.is_empty() || n.chars().count() > MAX_CLIENT_NAME || n.chars().any(char::is_control) {
            return Err(fail("client_name_invalid", "-"));
        }
        return Ok(n.to_string());
    }
    let found = env("COMPUTERNAME")
        .or_else(|| env("HOSTNAME"))
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
        .unwrap_or_default();
    let clean: String = found
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_CLIENT_NAME)
        .collect();
    Ok(if clean.is_empty() {
        "gstn".to_string()
    } else {
        clean
    })
}

/// `<host>/-/connect?redirect_port&state&code_challenge&client_name`.
pub fn connect_url(host: &Url, port: u16, state: &str, challenge: &str, name: &str) -> Result<Url> {
    let mut u = host
        .join(CONNECT_PATH)
        .map_err(|_| malformed("connect_url"))?;
    u.query_pairs_mut()
        .append_pair("redirect_port", &port.to_string())
        .append_pair("state", state)
        .append_pair("code_challenge", challenge)
        .append_pair("client_name", name);
    Ok(u)
}

// ── the loopback callback ──────────────────────────────────────────────

/// The one-shot HTTP listener on `127.0.0.1` the browser comes back to.
pub struct Callback {
    listener: TcpListener,
    port: u16,
}

impl Callback {
    pub fn listen() -> Result<Self> {
        let io_fail = |e: std::io::Error| {
            ClientError::local(
                ErrorCode::CliSetupFailed,
                format!("reason=listen_failed flow=loopback kind={:?}", e.kind()),
            )
        };
        let listener = TcpListener::bind(("127.0.0.1", 0)).map_err(io_fail)?;
        let port = listener.local_addr().map_err(io_fail)?.port();
        // The server accepts 1024..=65535 only; an OS that hands out a
        // privileged port is refused here rather than at the exchange.
        if port < 1024 {
            return Err(fail("port_below_1024", "loopback"));
        }
        listener.set_nonblocking(true).map_err(io_fail)?;
        Ok(Self { listener, port })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Wait for `GET /callback` and return its `code`. Other paths (a
    /// browser's `/favicon.ico`), unreadable or slow connections, and a
    /// callback with a wrong or missing `state` (answered 400, RFC 8252
    /// §8.9) are passed over and the wait goes on; only this setup's state
    /// ends it (with a code, or `error=access_denied`).
    pub fn wait(&self, state: &str, timeout: Duration) -> Result<Zeroizing<String>> {
        let deadline = Instant::now() + timeout;
        loop {
            if Instant::now() >= deadline {
                return Err(fail("callback_timeout", "loopback"));
            }
            match self.listener.accept() {
                Ok((stream, _)) => {
                    if let Some(done) = serve_one(stream, state, deadline) {
                        return done;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return Err(fail("callback_timeout", "loopback"));
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                // A connection reset before accept: wait for the next one.
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::ConnectionAborted
                            | std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::Interrupted
                    ) => {}
                Err(e) => {
                    return Err(ClientError::local(
                        ErrorCode::CliSetupFailed,
                        format!("reason=listen_failed flow=loopback kind={:?}", e.kind()),
                    ))
                }
            }
        }
    }
}

const PAGE_DONE: &str = "この PC を GitStation に接続しました。この画面を閉じて、ターミナルに戻ってください。<br>This PC is now connected to GitStation. Close this page and return to the terminal.";
const PAGE_CANCELLED: &str = "接続をキャンセルしました。この画面を閉じてください。<br>The connection was cancelled. Close this page.";
const PAGE_REFUSED: &str = "この接続は gstn setup が始めたものではありません。ターミナルで gstn setup をやり直してください。<br>This request did not come from this gstn setup. Run gstn setup again in the terminal.";
const PAGE_FAILED: &str = "接続できませんでした。ターミナルで gstn setup をやり直してください。<br>The connection failed. Run gstn setup again in the terminal.";

/// One connection: `None` to keep waiting, `Some` to end the wait.
fn serve_one(
    mut s: TcpStream,
    state: &str,
    deadline: Instant,
) -> Option<Result<Zeroizing<String>>> {
    // One connection gets at most 5 seconds, and never past the deadline.
    let end = deadline.min(Instant::now() + MAX_CONNECTION_TIME);
    if s.set_nonblocking(false).is_err() {
        return None;
    }
    let target = read_target(&mut s, end)?;
    let (path, query) = target.split_once('?').unwrap_or((target.as_str(), ""));
    if path != "/callback" {
        respond(&mut s, "404 Not Found", "Not found");
        return None;
    }
    let mut got_state = None;
    let mut code = None;
    let mut error = None;
    for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
        match k.as_ref() {
            "state" => got_state = Some(v.into_owned()),
            "code" => code = Some(Zeroizing::new(v.into_owned())),
            "error" => error = Some(v.into_owned()),
            _ => {}
        }
    }
    if !got_state.is_some_and(|g| same_secret(g.as_bytes(), state.as_bytes())) {
        // Not this setup's answer (another page or program on this PC):
        // refused, and the wait goes on.
        respond(&mut s, "400 Bad Request", PAGE_REFUSED);
        return None;
    }
    if let Some(e) = error {
        if e == "access_denied" {
            respond(&mut s, "200 OK", PAGE_CANCELLED);
            return Some(Err(fail("access_denied", "loopback")));
        }
        respond(&mut s, "400 Bad Request", PAGE_FAILED);
        return Some(Err(fail("callback_error", "loopback")));
    }
    match code {
        Some(c) if !c.is_empty() && c.len() <= 512 && c.bytes().all(|b| b.is_ascii_graphic()) => {
            respond(&mut s, "200 OK", PAGE_DONE);
            Some(Ok(c))
        }
        _ => {
            respond(&mut s, "400 Bad Request", PAGE_FAILED);
            Some(Err(fail("callback_invalid", "loopback")))
        }
    }
}

/// Equal in time independent of where the bytes differ (the length is not
/// secret: the state's length is fixed).
fn same_secret(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// The request target of a `GET` read by `end` (`None`: not a readable GET
/// request in time).
fn read_target(s: &mut TcpStream, end: Instant) -> Option<String> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return None;
        }
        s.set_read_timeout(Some(left)).ok()?;
        let n = s.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.len() > MAX_REQUEST_HEAD {
            return None;
        }
    }
    let head = std::str::from_utf8(&buf).ok()?;
    let line = head.lines().next()?;
    let mut parts = line.split(' ');
    match (parts.next(), parts.next(), parts.next()) {
        (Some("GET"), Some(target), Some(v)) if v.starts_with("HTTP/1.") => {
            Some(target.to_string())
        }
        _ => None,
    }
}

fn respond(s: &mut TcpStream, status: &str, text: &str) {
    let body = format!(
        "<!DOCTYPE html><html lang=\"ja\"><head><meta charset=\"utf-8\"><title>GitStation</title></head><body><p>{text}</p></body></html>"
    );
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nContent-Security-Policy: default-src 'none'\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    // The page is a courtesy to the browser: the outcome is decided by what
    // was received, and the terminal says it. A browser that went away
    // changes nothing.
    drop(s.write_all(resp.as_bytes()).and_then(|()| s.flush()));
}

// ── the server's answers ───────────────────────────────────────────────

/// One device token, as the server issued it.
pub struct Issued {
    pub id: i64,
    pub expires_at: String,
    pub token: Token,
}

/// The PC and its two tokens.
pub struct Connection {
    pub device_id: i64,
    /// gstn and git.
    pub personal: Issued,
    /// Claude Code (`is_agent`).
    pub agent: Issued,
}

fn parse_issued(v: &Value) -> Option<Issued> {
    let expires_at = v.get("expires_at")?.as_str()?.to_string();
    parse_utc(&expires_at)?;
    Some(Issued {
        id: v.get("id")?.as_i64()?,
        expires_at,
        token: Token::parse(v.get("token")?.as_str()?).ok()?,
    })
}

fn parse_connection(v: &Value) -> Result<Connection> {
    let c = v
        .get("connection")
        .ok_or_else(|| malformed("connection_missing"))?;
    let parsed = (|| {
        Some(Connection {
            device_id: c.get("device_id")?.as_i64()?,
            personal: parse_issued(c.get("personal")?)?,
            agent: parse_issued(c.get("agent")?)?,
        })
    })();
    parsed.ok_or_else(|| malformed("connection_malformed"))
}

/// Exchange the callback's code, once.
pub fn exchange_loopback(
    client: &ApiClient,
    code: &str,
    verifier: &str,
    port: u16,
) -> Result<Connection> {
    let body = json!({
        "grant_type": "loopback",
        "code": code,
        "code_verifier": verifier,
        "redirect_host": "127.0.0.1",
        "redirect_port": port,
    });
    let r = client.request(Method::Post, TOKEN_PATH, &[], Some(&body))?;
    match r.body.get("status").and_then(Value::as_str) {
        Some("connected") => parse_connection(&r.body),
        _ => Err(fail("unknown_status", "loopback")),
    }
}

/// A started device-code connection.
pub struct DeviceStart {
    device_code: Zeroizing<String>,
    pub user_code: String,
    pub verification_uri: String,
    pub expires_in: u64,
    pub interval: u64,
}

pub fn start_device(client: &ApiClient, host: &Url, name: &str) -> Result<DeviceStart> {
    let r = client.request(
        Method::Post,
        START_PATH,
        &[],
        Some(&json!({"client_name": name})),
    )?;
    let b = &r.body;
    let s = |k: &str| b.get(k).and_then(Value::as_str).map(sanitize);
    let n = |k: &str| b.get(k).and_then(Value::as_u64);
    let (Some(device_code), Some(user_code), Some(uri), Some(expires_in), Some(interval)) = (
        b.get("device_code").and_then(Value::as_str),
        s("user_code"),
        s("verification_uri"),
        n("expires_in"),
        n("interval"),
    ) else {
        return Err(malformed("device_start_malformed"));
    };
    // A server without a configured public origin answers a path.
    let verification_uri = if uri.starts_with('/') {
        host.join(&uri).map(String::from).unwrap_or(uri)
    } else {
        uri
    };
    Ok(DeviceStart {
        device_code: Zeroizing::new(device_code.to_string()),
        user_code,
        verification_uri,
        expires_in: expires_in.max(1),
        interval: interval.max(1),
    })
}

/// Poll until approved, denied or expired. `unit` is one second (tests
/// shorten it); every wait is `interval` units.
pub fn poll_device(client: &ApiClient, start: &DeviceStart, unit: Duration) -> Result<Connection> {
    let deadline =
        Instant::now() + unit.saturating_mul(u32::try_from(start.expires_in).unwrap_or(u32::MAX));
    let mut interval = start.interval;
    let body = json!({"grant_type": "device_code", "device_code": &*start.device_code});
    loop {
        std::thread::sleep(unit.saturating_mul(u32::try_from(interval).unwrap_or(u32::MAX)));
        if Instant::now() >= deadline {
            return Err(fail("expired_token", "device_code"));
        }
        let r = match client.request(Method::Post, TOKEN_PATH, &[], Some(&body)) {
            Ok(r) => r,
            // Rate-limited (FG-WEB-0010) or the network blinked: wait longer
            // and ask again while the code lives.
            Err(e) if e.retryable() => {
                interval = (interval * 2).min(MAX_POLL_INTERVAL);
                continue;
            }
            Err(e) => return Err(e),
        };
        let server_interval = r.body.get("interval").and_then(Value::as_u64);
        match r.body.get("status").and_then(Value::as_str) {
            Some("connected") => return parse_connection(&r.body),
            Some("authorization_pending") => {
                interval = server_interval
                    .unwrap_or(interval)
                    .clamp(1, MAX_POLL_INTERVAL);
            }
            // RFC 8628 §3.5: at least 5 seconds more; the server says how long.
            Some("slow_down") => {
                interval = server_interval
                    .unwrap_or(0)
                    .max(interval + 5)
                    .min(MAX_POLL_INTERVAL);
            }
            Some("access_denied") => return Err(fail("access_denied", "device_code")),
            Some("expired_token") => return Err(fail("expired_token", "device_code")),
            _ => return Err(fail("unknown_status", "device_code")),
        }
    }
}

// ── the whole connection ───────────────────────────────────────────────

pub struct Options {
    pub device_code: bool,
    pub client_name: String,
    pub callback_timeout: Duration,
    /// One second; tests shorten it.
    pub poll_unit: Duration,
}

/// Connect the PC: the browser flow, or the device code (asked for, or when
/// `open_browser` says no browser could be opened). `say` writes progress
/// for the person (stderr).
pub fn connect(
    cfg: &Config,
    opts: &Options,
    open_browser: &mut dyn FnMut(&Url) -> bool,
    say: &mut dyn FnMut(&str) -> Result<()>,
) -> Result<(Connection, &'static str)> {
    let client = ApiClient::new(cfg, None)?;
    if !opts.device_code {
        let pkce = Pkce::generate()?;
        let state = new_state()?;
        let cb = Callback::listen()?;
        let url = connect_url(
            &cfg.host,
            cb.port(),
            &state,
            &pkce.challenge,
            &opts.client_name,
        )?;
        if open_browser(&url) {
            say(&format!(
                "ブラウザで GitStation の「この PC を接続」を開きました。「接続する」を押してください（{} 分まで待ちます）。\nOpened GitStation's \"Connect this PC\" page in the browser: press 接続する (Connect).\nブラウザに出ないときは、この PC のブラウザで次を開いてください / If nothing opened, open: {url}",
                opts.callback_timeout.as_secs().div_ceil(60)
            ))?;
            let code = cb.wait(&state, opts.callback_timeout)?;
            let conn = exchange_loopback(&client, &code, &pkce.verifier, cb.port())?;
            return Ok((conn, "loopback"));
        }
        say("ブラウザを開けませんでした。コードで接続します。\nNo browser could be opened: connecting with a code instead.")?;
    }
    let start = start_device(&client, &cfg.host, &opts.client_name)?;
    say(&format!(
        "別の PC やスマートフォンのブラウザで {} を開き、コード {} を入力して承認してください（{} 分以内）。\nOpen {} in a browser, enter the code {} and approve it (within {} minutes).",
        start.verification_uri,
        start.user_code,
        start.expires_in.div_ceil(60),
        start.verification_uri,
        start.user_code,
        start.expires_in.div_ceil(60),
    ))?;
    let conn = poll_device(&client, &start, opts.poll_unit)?;
    Ok((conn, "device_code"))
}

/// Which of the PC's two tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    /// gstn and git.
    Personal,
    /// Claude Code.
    Agent,
}

impl Slot {
    pub const ALL: [Slot; 2] = [Slot::Personal, Slot::Agent];

    pub fn name(self) -> &'static str {
        match self {
            Self::Personal => "personal",
            Self::Agent => "agent",
        }
    }

    /// The credential-store key of this slot for `host`.
    pub fn key(self, host: &str) -> String {
        match self {
            Self::Personal => host.to_string(),
            Self::Agent => format!("{host}{AGENT_KEY_SUFFIX}"),
        }
    }
}

/// Store both tokens and their expiry. The backend name and any warnings.
pub fn save_connection(
    cfg: &Config,
    store: &TokenStore,
    conn: &Connection,
) -> Result<(&'static str, Vec<String>)> {
    let host = cfg.host_key();
    let mut warnings = Vec::new();
    let personal = store.save(&Slot::Personal.key(&host), &conn.personal.token)?;
    warnings.extend(personal.warnings);
    let agent = store.save(&Slot::Agent.key(&host), &conn.agent.token)?;
    warnings.extend(agent.warnings);
    let entry = DeviceMeta {
        device_id: conn.device_id,
        personal: SlotMeta::new(&conn.personal),
        agent: SlotMeta::new(&conn.agent),
    };
    if let Err(e) = update_meta(&cfg.dir, |m| {
        m.hosts.insert(host.clone(), entry);
    }) {
        warnings.push(format!(
            "the tokens are stored, but their expiry could not be written to {META_FILE} ({e}): gstn cannot renew them by itself; run gstn setup again before they expire"
        ));
    }
    Ok((personal.backend, warnings))
}

// ── devices.toml (no secrets) ──────────────────────────────────────────

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Meta {
    #[serde(default)]
    pub hosts: BTreeMap<String, DeviceMeta>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceMeta {
    pub device_id: i64,
    pub personal: SlotMeta,
    pub agent: SlotMeta,
}

impl DeviceMeta {
    fn slot_mut(&mut self, slot: Slot) -> &mut SlotMeta {
        match slot {
            Slot::Personal => &mut self.personal,
            Slot::Agent => &mut self.agent,
        }
    }

    pub fn slot(&self, slot: Slot) -> &SlotMeta {
        match slot {
            Slot::Personal => &self.personal,
            Slot::Agent => &self.agent,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SlotMeta {
    pub token_id: i64,
    /// The first 16 hex digits of the token's SHA-256: the stored token is
    /// renewed only while it is the one `gstn setup` stored (an `auth login`
    /// with another token, or `GSTN_TOKEN`, is left alone).
    pub fingerprint: String,
    /// RFC 3339 UTC (`YYYY-MM-DDTHH:MM:SSZ`).
    pub expires_at: String,
    /// Set when a renewal was refused for good: the reason; gstn then stops
    /// calling the server and asks for `gstn setup`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub needs_setup: Option<String>,
}

impl SlotMeta {
    fn new(i: &Issued) -> Self {
        Self {
            token_id: i.id,
            fingerprint: fingerprint(&i.token),
            expires_at: i.expires_at.clone(),
            needs_setup: None,
        }
    }
}

/// The first 16 hex digits of SHA-256(token).
pub fn fingerprint(token: &Token) -> String {
    Sha256::digest(token.expose().as_bytes())
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn meta_path(dir: &Path) -> PathBuf {
    dir.join(META_FILE)
}

pub fn read_meta(dir: &Path) -> std::result::Result<Meta, String> {
    match std::fs::read_to_string(meta_path(dir)) {
        Ok(t) => toml::from_str(&t).map_err(|_| "file_malformed".to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Meta::default()),
        Err(e) => Err(format!("unreadable: {:?}", e.kind())),
    }
}

fn update_meta(dir: &Path, change: impl FnOnce(&mut Meta)) -> std::result::Result<(), String> {
    let mut meta = read_meta(dir)?;
    change(&mut meta);
    std::fs::create_dir_all(dir).map_err(|e| format!("mkdir_failed: {:?}", e.kind()))?;
    let text = toml::to_string(&meta).map_err(|_| "serialize_failed".to_string())?;
    // Beside it, then renamed over it: never half a file.
    let tmp = dir.join(format!(".{META_FILE}.{}.tmp", std::process::id()));
    std::fs::write(&tmp, text).map_err(|e| format!("write_failed: {:?}", e.kind()))?;
    std::fs::rename(&tmp, meta_path(dir)).map_err(|e| {
        let left = std::fs::remove_file(&tmp).map_or(" temp_file_left", |()| "");
        format!("rename_failed: {:?}{left}", e.kind())
    })
}

/// Seconds since the epoch of `YYYY-MM-DDTHH:MM:SSZ` (the server's form).
pub fn parse_utc(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() != 20
        || b[4] != b'-'
        || b[7] != b'-'
        || b[10] != b'T'
        || b[13] != b':'
        || b[16] != b':'
        || b[19] != b'Z'
    {
        return None;
    }
    let num = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, mi, se) = (num(11..13)?, num(14..16)?, num(17..19)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || se > 60 {
        return None;
    }
    // Days from civil (H. Hinnant), proleptic Gregorian.
    let y = if mo <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + h * 3600 + mi * 60 + se)
}

pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

// ── renewal ────────────────────────────────────────────────────────────

/// What a renewal check did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Not a token `gstn setup` stored (no `devices.toml` entry).
    NotDevice,
    /// More than 13 days left.
    NotDue,
    /// Replaced; the new token is returned.
    Rotated,
    /// Another gstn replaced it meanwhile; its token is returned.
    RotatedElsewhere,
    /// Refused for good earlier or now: `gstn setup` again.
    NeedsSetup,
    /// Not renewed this time (network, server busy, clock): tried again on
    /// a later use.
    RetryLater,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotDevice => "not_device",
            Self::NotDue => "not_due",
            Self::Rotated => "rotated",
            Self::RotatedElsewhere => "rotated_elsewhere",
            Self::NeedsSetup => "needs_setup",
            Self::RetryLater => "retry_later",
        }
    }
}

pub struct Renewal {
    /// The token to use now (the new one after a renewal).
    pub token: Token,
    pub outcome: Outcome,
    /// FG-CLI-0011 when the token was due and was not renewed.
    pub problem: Option<ClientError>,
    /// The token's expiry after this check, when known.
    pub expires_at: Option<String>,
}

fn rotation_problem(slot: Slot, reason: &str, server: Option<&ClientError>) -> ClientError {
    let mut detail = format!("reason={reason} slot={}", slot.name());
    if let Some(e) = server {
        detail.push_str(&format!(" server_code={}", e.code_id()));
    }
    if reason != "network" && reason != "too_early" {
        detail.push_str(" (run gstn setup again)");
    }
    ClientError::local(ErrorCode::CliTokenRotationFailed, detail)
        .with_request_id(server.and_then(|e| e.request_id().map(str::to_string)))
}

/// The warning line of a problem (stderr; the command goes on).
pub fn warning_text(e: &ClientError) -> String {
    let mut s = format!("{} [{}", e.user_message(), e.code_id());
    if let Some(r) = e.request_id() {
        s.push_str(&format!(" request_id={r}"));
    }
    s.push(']');
    if let Some(d) = e.detail() {
        s.push_str(&format!(" {d}"));
    }
    s
}

/// Renew `token` (the one stored for `slot`) when it is due, waiting at most
/// [`RENEW_LOCK_WAIT`] for another gstn's renewal. `now` is the Unix time
/// (a parameter for the tests).
pub fn renew_if_due(
    cfg: &Config,
    store: &TokenStore,
    slot: Slot,
    token: Token,
    now: i64,
) -> Renewal {
    renew_if_due_waiting(cfg, store, slot, token, now, RENEW_LOCK_WAIT)
}

/// What the stored metadata says about `token`.
enum Pre {
    Due(SlotMeta),
    Stop(Outcome, Option<ClientError>, Option<String>),
}

fn precheck(cfg: &Config, host: &str, slot: Slot, token: &Token, now: i64) -> Pre {
    let meta = match read_meta(&cfg.dir) {
        Ok(m) => m,
        Err(e) => {
            return Pre::Stop(
                Outcome::RetryLater,
                Some(rotation_problem(
                    slot,
                    &format!("meta_unreadable ({e})"),
                    None,
                )),
                None,
            )
        }
    };
    let Some(entry) = meta.hosts.get(host) else {
        return Pre::Stop(Outcome::NotDevice, None, None);
    };
    let sm = entry.slot(slot).clone();
    if sm.fingerprint != fingerprint(token) {
        return Pre::Stop(Outcome::NotDevice, None, None);
    }
    if let Some(reason) = &sm.needs_setup {
        return Pre::Stop(
            Outcome::NeedsSetup,
            Some(rotation_problem(slot, reason, None)),
            Some(sm.expires_at),
        );
    }
    let Some(expires) = parse_utc(&sm.expires_at) else {
        return Pre::Stop(
            Outcome::RetryLater,
            Some(rotation_problem(slot, "expiry_unreadable", None)),
            None,
        );
    };
    if expires - now >= i64::try_from(ROTATE_WHEN_LEFT_SECS).unwrap_or(i64::MAX) {
        return Pre::Stop(Outcome::NotDue, None, Some(sm.expires_at));
    }
    Pre::Due(sm)
}

/// One gstn renews at a time on this PC (git's credential helper, an IDE and
/// Claude Code may run at once): two renewals of the same old token would
/// make the server see a reuse and disconnect the PC (ADR-0044 §5). The lock
/// is a file created exclusively in the config directory; one left by a
/// crashed gstn is stale after `stale_after`.
struct RenewLock {
    path: PathBuf,
}

enum Lock {
    Held(RenewLock),
    Busy,
    Failed(String),
}

impl RenewLock {
    fn acquire(dir: &Path, wait: Duration, stale_after: Duration) -> Lock {
        let path = dir.join(RENEW_LOCK_FILE);
        let start = Instant::now();
        loop {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(mut f) => {
                    // The holder's pid is for a person reading the file; the
                    // lock is the file's existence.
                    drop(f.write_all(std::process::id().to_string().as_bytes()));
                    return Lock::Held(RenewLock { path });
                }
                // Windows answers PermissionDenied for a file being deleted.
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::PermissionDenied
                    ) =>
                {
                    let stale = std::fs::metadata(&path)
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.elapsed().ok())
                        .is_some_and(|age| age > stale_after);
                    if stale {
                        if let Err(e) = std::fs::remove_file(&path) {
                            if e.kind() != std::io::ErrorKind::NotFound {
                                return Lock::Failed(format!("stale_lock_kept: {:?}", e.kind()));
                            }
                        }
                        continue;
                    }
                    if start.elapsed() >= wait {
                        return Lock::Busy;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) => return Lock::Failed(format!("{:?}", e.kind())),
            }
        }
    }
}

impl Drop for RenewLock {
    fn drop(&mut self) {
        // Best effort: a lock file left behind is stale after a while and
        // then removed by the next renewal.
        drop(std::fs::remove_file(&self.path));
    }
}

/// [`renew_if_due`] with the lock wait as a parameter (tests).
pub fn renew_if_due_waiting(
    cfg: &Config,
    store: &TokenStore,
    slot: Slot,
    token: Token,
    now: i64,
    lock_wait: Duration,
) -> Renewal {
    let host = cfg.host_key();
    let stop = |token, outcome, problem, expires_at| Renewal {
        token,
        outcome,
        problem,
        expires_at,
    };
    let due = match precheck(cfg, &host, slot, &token, now) {
        Pre::Due(sm) => sm,
        Pre::Stop(o, p, e) => return stop(token, o, p, e),
    };
    let stale_after = cfg.timeout + cfg.connect_timeout + Duration::from_secs(60);
    let _lock = match RenewLock::acquire(&cfg.dir, lock_wait, stale_after) {
        Lock::Held(l) => l,
        // Another gstn is renewing: use the current token this time (it is
        // valid until the new one is first used, plus 60 seconds).
        Lock::Busy => return stop(token, Outcome::RetryLater, None, Some(due.expires_at)),
        Lock::Failed(why) => {
            return stop(
                token,
                Outcome::RetryLater,
                Some(rotation_problem(
                    slot,
                    &format!("lock_failed ({why})"),
                    None,
                )),
                Some(due.expires_at),
            )
        }
    };
    // Under the lock: another gstn may have renewed it while we waited.
    match store.load(&slot.key(&host), None) {
        Ok(Some(l)) if l.token != token => {
            let expires_at = read_meta(&cfg.dir)
                .ok()
                .and_then(|m| m.hosts.get(&host).map(|d| d.slot(slot).expires_at.clone()));
            return stop(l.token, Outcome::RotatedElsewhere, None, expires_at);
        }
        Ok(_) => {}
        Err(e) => {
            return stop(
                token,
                Outcome::RetryLater,
                Some(rotation_problem(slot, "store_unreadable", Some(&e))),
                Some(due.expires_at),
            )
        }
    }
    let sm = match precheck(cfg, &host, slot, &token, now) {
        Pre::Due(sm) => sm,
        Pre::Stop(o, p, e) => return stop(token, o, p, e),
    };
    rotate_now(cfg, store, slot, token, sm, &host)
}

/// Ask the server for the replacement (under the lock).
fn rotate_now(
    cfg: &Config,
    store: &TokenStore,
    slot: Slot,
    token: Token,
    sm: SlotMeta,
    host: &str,
) -> Renewal {
    let host = host.to_string();
    let keep = |token: Token, outcome, problem, expires_at| Renewal {
        token,
        outcome,
        problem,
        expires_at,
    };
    let answer = ApiClient::new(cfg, Some(token.clone()))
        .and_then(|c| c.request(Method::Post, ROTATE_PATH, &[], None));
    let err = match answer {
        Ok(r) => {
            let Some(issued) = parse_issued(&r.body) else {
                return keep(
                    token,
                    Outcome::RetryLater,
                    Some(rotation_problem(slot, "answer_malformed", None)),
                    Some(sm.expires_at),
                );
            };
            if let Err(e) = store.save(&slot.key(&host), &issued.token) {
                // The new token is lost; the old one works for 24 hours and
                // the next renewal is answered `already_replaced`.
                return keep(
                    token,
                    Outcome::NeedsSetup,
                    Some(rotation_problem(slot, "store_failed", Some(&e))),
                    Some(sm.expires_at),
                );
            }
            let written = update_meta(&cfg.dir, |m| {
                if let Some(d) = m.hosts.get_mut(&host) {
                    *d.slot_mut(slot) = SlotMeta::new(&issued);
                }
            });
            let problem = written
                .err()
                .map(|e| rotation_problem(slot, &format!("meta_write_failed ({e})"), None));
            return keep(
                issued.token,
                Outcome::Rotated,
                problem,
                Some(issued.expires_at),
            );
        }
        Err(e) => e,
    };
    let code = ErrorCode::parse(err.code_id());
    let final_reason = match (code, err.server_reason()) {
        (Some(ErrorCode::DeviceTokenRotationRefused), Some("too_early")) => {
            return keep(
                token,
                Outcome::RetryLater,
                Some(rotation_problem(slot, "too_early", Some(&err))),
                Some(sm.expires_at),
            )
        }
        (Some(ErrorCode::DeviceTokenRotationRefused), Some("already_replaced")) => {
            // Another gstn on this PC may have renewed it a moment ago.
            if let Ok(Some(l)) = store.load(&slot.key(&host), None) {
                if l.token.expose() != token.expose() {
                    let now_meta = read_meta(&cfg.dir).ok();
                    let expires_at = now_meta
                        .as_ref()
                        .and_then(|m| m.hosts.get(&host))
                        .map(|d| d.slot(slot).expires_at.clone());
                    return keep(l.token, Outcome::RotatedElsewhere, None, expires_at);
                }
            }
            "already_replaced".to_string()
        }
        (Some(ErrorCode::DeviceTokenRotationRefused), r) => r.unwrap_or("refused").to_string(),
        (Some(ErrorCode::DeviceTokenReuseDetected), _) => "token_reuse".to_string(),
        (Some(ErrorCode::Unauthenticated), _) => "token_rejected".to_string(),
        _ => {
            let reason = if err.retryable() {
                "network"
            } else {
                "server_error"
            };
            return keep(
                token,
                Outcome::RetryLater,
                Some(rotation_problem(slot, reason, Some(&err))),
                Some(sm.expires_at),
            );
        }
    };
    // Only over the entry of this token (never over a fresh one).
    let ours = fingerprint(&token);
    let marked = update_meta(&cfg.dir, |m| {
        if let Some(d) = m.hosts.get_mut(&host) {
            let s = d.slot_mut(slot);
            if s.fingerprint == ours {
                s.needs_setup = Some(final_reason.clone());
            }
        }
    });
    let mut problem = rotation_problem(slot, &final_reason, Some(&err));
    if let Err(e) = marked {
        problem = rotation_problem(
            slot,
            &format!("{final_reason}; meta_write_failed ({e})"),
            Some(&err),
        );
    }
    keep(
        token,
        Outcome::NeedsSetup,
        Some(problem),
        Some(sm.expires_at),
    )
}

// ── Claude Code (plan 24 P5) ───────────────────────────────────────────

/// The MCP server's name in Claude Code.
pub const MCP_NAME: &str = "gitstation";
const CLAUDE_TIMEOUT: Duration = Duration::from_secs(30);

/// Runs `claude` with an argument vector: the exit code, `None` when it
/// did not finish in time.
pub type ClaudeRun<'a> = dyn FnMut(&[&str]) -> std::io::Result<Option<i32>> + 'a;

/// What the registration did.
#[derive(Debug)]
pub enum McpRegistration {
    Registered,
    /// `claude` is not on PATH: not an error, setup shows the command.
    ClaudeNotFound,
    /// FG-CLI-0015 (a warning: the tokens are stored either way).
    Failed(ClientError),
}

/// The command a person runs by hand (shown, never run through a shell).
pub fn mcp_add_command(exe: &str) -> String {
    let exe = if exe.contains(' ') {
        format!("\"{exe}\"")
    } else {
        exe.to_string()
    };
    format!("claude mcp add --scope user {MCP_NAME} -- {exe} mcp")
}

/// Register `gstn mcp` with Claude Code at user scope, once: an existing
/// entry (another gstn path, an older setup) is removed first, so running
/// setup again leaves exactly one.
pub fn register_mcp(exe: &str, run: &mut ClaudeRun<'_>) -> McpRegistration {
    let failed = |detail: String| {
        McpRegistration::Failed(ClientError::local(
            ErrorCode::CliMcpRegistrationFailed,
            detail,
        ))
    };
    // A missing entry makes `remove` fail: expected, the add decides.
    match run(&["mcp", "remove", "--scope", "user", MCP_NAME]) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return McpRegistration::ClaudeNotFound
        }
        Err(e) => return failed(format!("reason=claude_not_runnable kind={:?}", e.kind())),
        Ok(_) => {}
    }
    match run(&["mcp", "add", "--scope", "user", MCP_NAME, "--", exe, "mcp"]) {
        Ok(Some(0)) => McpRegistration::Registered,
        Ok(Some(code)) => failed(format!("reason=add_failed exit={code}")),
        Ok(None) => failed("reason=claude_timeout".to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => McpRegistration::ClaudeNotFound,
        Err(e) => failed(format!("reason=claude_not_runnable kind={:?}", e.kind())),
    }
}

/// The real runner: `bin` with the arguments, no shell, 30 s.
pub fn claude_runner(bin: &str) -> impl FnMut(&[&str]) -> std::io::Result<Option<i32>> + '_ {
    move |args: &[&str]| {
        let mut child = std::process::Command::new(bin)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()?;
        let start = Instant::now();
        loop {
            if let Some(st) = child.try_wait()? {
                return Ok(Some(st.code().unwrap_or(-1)));
            }
            if start.elapsed() > CLAUDE_TIMEOUT {
                // Best effort: the outcome is the timeout either way.
                drop(child.kill().and_then(|()| child.wait()));
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

// ── the browser ────────────────────────────────────────────────────────

/// Open `url` in this PC's browser (an argument vector, never a shell
/// string). `false` when there is no browser to open: `GSTN_NO_BROWSER`, a
/// Linux session without a display (SSH), or the opener failed.
pub fn open_browser(url: &Url, env: &dyn Fn(&str) -> Option<String>) -> bool {
    if env("GSTN_NO_BROWSER").is_some_and(|v| !v.is_empty() && v != "0") {
        return false;
    }
    let mut cmd = if cfg!(windows) {
        let mut c = std::process::Command::new("rundll32.exe");
        c.arg("url.dll,FileProtocolHandler").arg(url.as_str());
        c
    } else {
        let display = env("DISPLAY").is_some_and(|d| !d.is_empty())
            || env("WAYLAND_DISPLAY").is_some_and(|d| !d.is_empty());
        if !display {
            return false;
        }
        let mut c = std::process::Command::new("xdg-open");
        c.arg(url.as_str());
        c
    };
    let Ok(mut child) = cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    else {
        return false;
    };
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(st)) => return st.success(),
            Ok(None) if start.elapsed() > Duration::from_secs(10) => {
                // A launcher that hangs is not a browser we can rely on;
                // the device code is offered instead.
                // Best effort: the launcher is abandoned either way.
                drop(child.kill().and_then(|()| child.wait()));
                return false;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(_) => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_matches_rfc7636_appendix_b() {
        let p = Pkce::from_verifier(Zeroizing::new(
            "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk".to_string(),
        ));
        assert_eq!(p.challenge, "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
        let g = Pkce::generate().expect("rng");
        assert_eq!(g.verifier.len(), 43);
        assert_eq!(g.challenge.len(), 43);
        let s = new_state().expect("rng");
        assert_eq!(s.len(), 32);
        assert!(s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'));
        assert_ne!(new_state().expect("rng"), s);
    }

    #[test]
    fn utc_times_parse_to_unix_seconds() {
        assert_eq!(parse_utc("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_utc("2000-03-01T00:00:00Z"), Some(951_868_800));
        assert_eq!(parse_utc("2026-12-05T12:34:56Z"), Some(1_796_474_096));
        for bad in [
            "2026-12-05 12:34:56Z",
            "2026-13-01T00:00:00Z",
            "2026-12-05T12:34:56",
            "x",
        ] {
            assert_eq!(parse_utc(bad), None, "{bad}");
        }
    }

    #[test]
    fn the_connect_url_carries_the_four_parameters() {
        let host = Url::parse("https://git.example.internal/").expect("url");
        let u = connect_url(&host, 50123, "st", "ch", "PC 1").expect("url");
        assert_eq!(
            u.as_str(),
            "https://git.example.internal/-/connect?redirect_port=50123&state=st&code_challenge=ch&client_name=PC+1"
        );
    }

    #[test]
    fn the_client_name_is_checked_or_derived() {
        let env = |k: &str| (k == "COMPUTERNAME" || k == "HOSTNAME").then(|| "WS-01\n".to_string());
        assert_eq!(client_name(&env, None).expect("name"), "WS-01");
        assert_eq!(client_name(&env, Some(" mine ")).expect("name"), "mine");
        for bad in ["", "a\u{7}b", &"x".repeat(81)] {
            let e = client_name(&env, Some(bad)).expect_err("bad name");
            assert_eq!(e.code_id(), "FG-CLI-0010");
        }
    }

    /// Plan 24 P5: `remove` (a missing entry is fine) then `add`, as an
    /// argument vector; running it again gives the same calls.
    #[test]
    fn mcp_registration_replaces_the_entry_at_user_scope() {
        let mut calls: Vec<Vec<String>> = Vec::new();
        let mut run = |a: &[&str]| {
            calls.push(a.iter().map(|s| (*s).to_string()).collect());
            Ok(Some(if a[1] == "remove" { 1 } else { 0 }))
        };
        assert!(matches!(
            register_mcp("C:/Tools/gstn.exe", &mut run),
            McpRegistration::Registered
        ));
        assert_eq!(
            calls,
            [
                vec!["mcp", "remove", "--scope", "user", "gitstation"],
                vec![
                    "mcp",
                    "add",
                    "--scope",
                    "user",
                    "gitstation",
                    "--",
                    "C:/Tools/gstn.exe",
                    "mcp"
                ],
            ]
        );
    }

    #[test]
    fn a_failed_mcp_registration_is_a_warning() {
        let mut run = |a: &[&str]| Ok(Some(if a[1] == "add" { 3 } else { 0 }));
        match register_mcp("/usr/local/bin/gstn", &mut run) {
            McpRegistration::Failed(e) => {
                assert_eq!(e.code_id(), "FG-CLI-0015");
                assert!(e
                    .detail()
                    .unwrap_or_default()
                    .contains("reason=add_failed exit=3"));
            }
            other @ (McpRegistration::Registered | McpRegistration::ClaudeNotFound) => {
                panic!("{other:?}")
            }
        }
        let mut slow = |_: &[&str]| Ok(None);
        assert!(matches!(
            register_mcp("gstn", &mut slow),
            McpRegistration::Failed(_)
        ));
        let mut absent = |_: &[&str]| Err(std::io::Error::from(std::io::ErrorKind::NotFound));
        assert!(matches!(
            register_mcp("gstn", &mut absent),
            McpRegistration::ClaudeNotFound
        ));
        assert_eq!(
            mcp_add_command("C:/Program Files/gstn/gstn.exe"),
            "claude mcp add --scope user gitstation -- \"C:/Program Files/gstn/gstn.exe\" mcp"
        );
    }

    #[test]
    fn slots_have_their_own_keys() {
        assert_eq!(Slot::Personal.key("https://h"), "https://h");
        assert_eq!(Slot::Agent.key("https://h"), "https://h#agent");
    }
}
