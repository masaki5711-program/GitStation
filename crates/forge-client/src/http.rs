//! The HTTP client: base URL, bearer token, timeouts, error mapping, paging.
//!
//! Safety rules, each with a test:
//! - the token is sent only to the configured host: a path that would leave it
//!   (`//other`, `http://other/..`) is a usage error before any request;
//! - redirects are not followed (a redirect would carry the token elsewhere);
//! - the response body is read up to a limit;
//! - every request has a connect and a total timeout.

use crate::config::Config;
use crate::error::{ClientError, Result};
use crate::store::Token;
use forge_errors::ErrorCode;
use serde_json::Value;
use std::io::Read;
use url::Url;

pub(crate) const MAX_BODY_BYTES: u64 = 16 * 1024 * 1024;
/// A cursor loop that never ends (a broken server) stops here.
const MAX_PAGES: usize = 10_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Put,
    Patch,
    Delete,
}

impl Method {
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_uppercase().as_str() {
            "GET" => Some(Self::Get),
            "POST" => Some(Self::Post),
            "PUT" => Some(Self::Put),
            "PATCH" => Some(Self::Patch),
            "DELETE" => Some(Self::Delete),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
        }
    }

    fn to_reqwest(self) -> reqwest::Method {
        match self {
            Self::Get => reqwest::Method::GET,
            Self::Post => reqwest::Method::POST,
            Self::Put => reqwest::Method::PUT,
            Self::Patch => reqwest::Method::PATCH,
            Self::Delete => reqwest::Method::DELETE,
        }
    }
}

#[derive(Debug)]
pub struct ApiResponse {
    pub status: u16,
    pub body: Value,
    pub request_id: Option<String>,
    /// Size of the response body on the wire.
    pub bytes: usize,
}

/// Bounds of `--paginate`: a hostile or broken server cannot grow memory
/// without limit.
#[derive(Debug, Clone, Copy)]
pub struct PageLimits {
    pub max_pages: usize,
    pub max_items: usize,
    pub max_bytes: usize,
}

impl Default for PageLimits {
    fn default() -> Self {
        Self {
            max_pages: MAX_PAGES,
            max_items: 200_000,
            max_bytes: 64 * 1024 * 1024,
        }
    }
}

pub struct ApiClient {
    http: reqwest::blocking::Client,
    base: Url,
    token: Option<Token>,
    /// Sent with every request (`gstn mcp`: `Forge-Context-Audience:
    /// agent`, M3 X5).
    headers: Vec<(&'static str, &'static str)>,
}

/// Everything but the RFC 3986 unreserved characters is percent-encoded, so a
/// space is `%20` and a literal `+` is `%2B`.
const QUERY_COMPONENT: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

fn encode_component(raw: &str) -> String {
    percent_encoding::utf8_percent_encode(raw, QUERY_COMPONENT).to_string()
}

/// Read an answer: a 2xx body as JSON (empty: null), any other status as
/// the API v1 error body.
fn answer(res: reqwest::blocking::Response) -> Result<ApiResponse> {
    let status = res.status().as_u16();
    let header_id = res
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let mut bytes = Vec::new();
    res.take(MAX_BODY_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| {
            ClientError::local(
                ErrorCode::CliServerUnreachable,
                format!(
                    "reason={}",
                    if e.kind() == std::io::ErrorKind::TimedOut {
                        "timeout"
                    } else {
                        "other"
                    }
                ),
            )
        })?;
    if bytes.len() as u64 > MAX_BODY_BYTES {
        return Err(invalid(status, "body_too_large"));
    }
    let parsed: std::result::Result<Value, _> = if bytes.is_empty() {
        Ok(Value::Null)
    } else {
        serde_json::from_slice(&bytes)
    };
    if (200..300).contains(&status) {
        let body = parsed.map_err(|_| invalid(status, "not_json"))?;
        return Ok(ApiResponse {
            status,
            body,
            request_id: header_id,
            bytes: bytes.len(),
        });
    }
    if (300..400).contains(&status) {
        return Err(invalid(status, "unexpected_redirect"));
    }
    // An error: the API v1 error body, or something else (a proxy page).
    let v = parsed.map_err(|_| invalid(status, "error_body_not_json"))?;
    let code = v.get("error_code").and_then(Value::as_str);
    let msg = v.get("user_message").and_then(Value::as_str);
    match (code, msg) {
        (Some(code), Some(msg)) => {
            let rid = v
                .get("request_id")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or(header_id);
            let reason = v.get("reason").and_then(Value::as_str);
            Err(ClientError::from_server(status, code, msg, rid.as_deref())
                .with_server_reason(reason))
        }
        _ => Err(invalid(status, "error_body_unrecognized")),
    }
}

impl ApiClient {
    pub fn new(cfg: &Config, token: Option<Token>) -> Result<Self> {
        let mut b = reqwest::blocking::Client::builder()
            .timeout(cfg.timeout)
            .connect_timeout(cfg.connect_timeout)
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("gstn/", env!("CARGO_PKG_VERSION")));
        if let Some(path) = &cfg.ca_file {
            let pem = std::fs::read(path).map_err(|_| {
                ClientError::local(
                    ErrorCode::CliConfigInvalid,
                    format!(
                        "config_key=ca_file reason=unreadable path={}",
                        path.display()
                    ),
                )
            })?;
            let certs = reqwest::Certificate::from_pem_bundle(&pem).map_err(|_| {
                ClientError::local(
                    ErrorCode::CliConfigInvalid,
                    format!("config_key=ca_file reason=invalid path={}", path.display()),
                )
            })?;
            for c in certs {
                b = b.add_root_certificate(c);
            }
        }
        let http = b.build().map_err(|e| {
            ClientError::local(
                ErrorCode::CliConfigInvalid,
                format!("reason=client_build ({})", kind(&e)),
            )
        })?;
        Ok(Self {
            http,
            base: cfg.host.clone(),
            token,
            headers: Vec::new(),
        })
    }

    /// The same client, sending `name: value` with every request.
    #[must_use]
    pub fn with_header(mut self, name: &'static str, value: &'static str) -> Self {
        self.headers.push((name, value));
        self
    }

    /// Resolve `path` against the configured host and refuse anything else.
    pub fn url_for(&self, path: &str, query: &[(String, String)]) -> Result<Url> {
        let usage = |why: &str| {
            ClientError::local(
                ErrorCode::CliUsageInvalid,
                format!("reason=path_invalid ({why})"),
            )
        };
        if !path.starts_with('/')
            || path.starts_with("//")
            || path.contains("://")
            || path.contains('\\')
        {
            return Err(usage(
                "a path on the configured host starting with a single /",
            ));
        }
        if path.chars().any(|c| c.is_control() || c == ' ') {
            return Err(usage("no spaces or control characters"));
        }
        let mut url = self
            .base
            .join(path)
            .map_err(|_| usage("not a valid path"))?;
        if url.origin() != self.base.origin() {
            return Err(usage("it leaves the configured host"));
        }
        if !query.is_empty() {
            // Not `query_pairs_mut().append_pair`: that is form-encoding
            // (space -> `+`), and the server decodes `+` literally.
            let encoded: Vec<String> = query
                .iter()
                .map(|(k, v)| format!("{}={}", encode_component(k), encode_component(v)))
                .collect();
            url.set_query(Some(&encoded.join("&")));
        }
        Ok(url)
    }

    pub fn request(
        &self,
        method: Method,
        path: &str,
        query: &[(String, String)],
        body: Option<&Value>,
    ) -> Result<ApiResponse> {
        let url = self.url_for(path, query)?;
        let mut req = self
            .http
            .request(method.to_reqwest(), url)
            .header(reqwest::header::ACCEPT, "application/json");
        if let Some(t) = &self.token {
            req = req.bearer_auth(t.expose());
        }
        for (name, value) in &self.headers {
            req = req.header(*name, *value);
        }
        if let Some(b) = body {
            req = req.json(b);
        }
        answer(req.send().map_err(unreachable)?)
    }

    /// `PUT` the bytes of `file` (`len` bytes) to `path` with `bearer` as the
    /// token (M4 C6: a CI job's artifact, with the job's own token, not
    /// this client's). The answer is read as [`ApiClient::request`]'s; the
    /// whole call may take `timeout`.
    pub fn upload_file(
        &self,
        path: &str,
        query: &[(String, String)],
        bearer: &str,
        file: std::fs::File,
        len: u64,
        timeout: std::time::Duration,
    ) -> Result<ApiResponse> {
        let url = self.url_for(path, query)?;
        let req = self
            .http
            .put(url)
            .timeout(timeout)
            .header(reqwest::header::ACCEPT, "application/json")
            .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
            .bearer_auth(bearer)
            .body(reqwest::blocking::Body::sized(file, len));
        answer(req.send().map_err(unreachable)?)
    }

    /// `GET` `path` with `bearer` as the token and copy the body (at most
    /// `max` bytes) into `out`; the bytes copied. An error answer is read as
    /// [`ApiClient::request`]'s.
    pub fn download_to(
        &self,
        path: &str,
        bearer: Option<&str>,
        out: &mut dyn std::io::Write,
        max: u64,
        timeout: std::time::Duration,
    ) -> Result<u64> {
        let url = self.url_for(path, &[])?;
        let mut req = self.http.get(url).timeout(timeout);
        match (bearer, &self.token) {
            (Some(b), _) => req = req.bearer_auth(b),
            (None, Some(t)) => req = req.bearer_auth(t.expose()),
            (None, None) => {}
        }
        for (name, value) in &self.headers {
            req = req.header(*name, *value);
        }
        self.stream_to(req, out, max)
    }

    /// POST `body` as JSON and stream a binary answer into `out` (plan 16
    /// §11.3 P2: the builder's ZIP), bounded like [`Self::download_to`].
    pub fn download_post_to(
        &self,
        path: &str,
        body: &Value,
        out: &mut dyn std::io::Write,
        max: u64,
        timeout: std::time::Duration,
    ) -> Result<u64> {
        let url = self.url_for(path, &[])?;
        let mut req = self.http.post(url).timeout(timeout).json(body);
        if let Some(t) = &self.token {
            req = req.bearer_auth(t.expose());
        }
        for (name, value) in &self.headers {
            req = req.header(*name, *value);
        }
        self.stream_to(req, out, max)
    }

    fn stream_to(
        &self,
        req: reqwest::blocking::RequestBuilder,
        out: &mut dyn std::io::Write,
        max: u64,
    ) -> Result<u64> {
        let res = req.send().map_err(unreachable)?;
        let status = res.status().as_u16();
        if !(200..300).contains(&status) {
            return answer(res).map(|_| 0);
        }
        let copied = std::io::copy(&mut res.take(max + 1), out).map_err(|e| {
            ClientError::local(
                ErrorCode::CliServerUnreachable,
                format!(
                    "reason={}",
                    if e.kind() == std::io::ErrorKind::TimedOut {
                        "timeout"
                    } else {
                        "download"
                    }
                ),
            )
        })?;
        if copied > max {
            return Err(invalid(status, "body_too_large"));
        }
        Ok(copied)
    }

    /// GET every page of a list route and merge the items. The result has the
    /// list shape of API v1 (`items`, `next_cursor: null`, `has_more: false`).
    pub fn get_all_pages(&self, path: &str, query: &[(String, String)]) -> Result<ApiResponse> {
        self.get_all_pages_limited(path, query, PageLimits::default())
    }

    pub fn get_all_pages_limited(
        &self,
        path: &str,
        query: &[(String, String)],
        limits: PageLimits,
    ) -> Result<ApiResponse> {
        self.get_all_keyset(path, query, limits, &LIST_PAGES)
    }

    /// GET every page of a keyset-paged route (`shape` names the item list,
    /// the next-cursor field and the query parameter that carries it) and
    /// merge the items, within `limits`.
    pub fn get_all_keyset(
        &self,
        path: &str,
        query: &[(String, String)],
        limits: PageLimits,
        shape: &PageShape,
    ) -> Result<ApiResponse> {
        let mut items: Vec<Value> = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut total_bytes = 0usize;
        for _ in 0..limits.max_pages {
            let mut q: Vec<(String, String)> = query
                .iter()
                .filter(|(k, _)| k != shape.param)
                .cloned()
                .collect();
            if let Some(c) = &cursor {
                q.push((shape.param.to_string(), c.clone()));
            }
            let page = self.request(Method::Get, path, &q, None)?;
            let Some(arr) = page.body.get(shape.items_key).and_then(Value::as_array) else {
                return Err(invalid(page.status, "not_a_list_response"));
            };
            total_bytes = total_bytes.saturating_add(page.bytes);
            if total_bytes > limits.max_bytes {
                return Err(invalid(page.status, "paginate_bytes_limit"));
            }
            if items.len().saturating_add(arr.len()) > limits.max_items {
                return Err(invalid(page.status, "paginate_items_limit"));
            }
            items.extend(arr.iter().cloned());
            let next = match page.body.get(shape.next_key) {
                Some(Value::String(next)) if !shape.numeric => Some(next.clone()),
                Some(Value::Number(n)) if shape.numeric => Some(n.to_string()),
                Some(Value::Null) | None => None,
                Some(_) => return Err(invalid(page.status, "next_cursor_malformed")),
            };
            match next {
                Some(next) => {
                    if !seen.insert(next.clone()) {
                        return Err(invalid(page.status, "cursor_repeated"));
                    }
                    cursor = Some(next);
                }
                None => {
                    let mut body = serde_json::Map::new();
                    body.insert(shape.items_key.to_string(), Value::Array(items));
                    body.insert(shape.next_key.to_string(), Value::Null);
                    if shape.has_more {
                        body.insert("has_more".to_string(), Value::Bool(false));
                    }
                    return Ok(ApiResponse {
                        status: page.status,
                        body: Value::Object(body),
                        request_id: page.request_id,
                        bytes: total_bytes,
                    });
                }
            }
        }
        Err(invalid(200, "too_many_pages"))
    }
}

/// The paging shape of a list route.
#[derive(Debug, Clone, Copy)]
pub struct PageShape {
    /// The response field holding the rows.
    pub items_key: &'static str,
    /// The response field holding the next cursor (`null` on the last page).
    pub next_key: &'static str,
    /// The query parameter that carries the cursor back.
    pub param: &'static str,
    /// The cursor is a number (a user id), not a string.
    pub numeric: bool,
    /// The response also has `has_more`.
    pub has_more: bool,
}

/// `{items, next_cursor, has_more}` with `?cursor=` (projects, groups).
pub const LIST_PAGES: PageShape = PageShape {
    items_key: "items",
    next_key: "next_cursor",
    param: "cursor",
    numeric: false,
    has_more: true,
};

/// `{members, next_after}` with `?after=<user id>` (members).
pub const MEMBER_PAGES: PageShape = PageShape {
    items_key: "members",
    next_key: "next_after",
    param: "after",
    numeric: true,
    has_more: false,
};

/// `{merge_requests, next_before}` with `?before=<iid>` (merge requests,
/// newest first).
pub const MR_PAGES: PageShape = PageShape {
    items_key: "merge_requests",
    next_key: "next_before",
    param: "before",
    numeric: true,
    has_more: false,
};

fn kind(e: &reqwest::Error) -> &'static str {
    if e.is_timeout() {
        "timeout"
    } else if e.is_connect() {
        "connect"
    } else {
        "other"
    }
}

fn unreachable(e: reqwest::Error) -> ClientError {
    // reqwest's Display can include the URL with its query; only the class
    // goes into the message. A TLS failure shows up as a connect error whose
    // source chain mentions the certificate.
    let mut chain = String::new();
    let mut src: Option<&dyn std::error::Error> = Some(&e);
    while let Some(s) = src {
        chain.push_str(&s.to_string().to_ascii_lowercase());
        chain.push(' ');
        src = s.source();
    }
    let reason =
        if chain.contains("certificate") || chain.contains("tls") || chain.contains("handshake") {
            "tls"
        } else {
            kind(&e)
        };
    ClientError::local(ErrorCode::CliServerUnreachable, format!("reason={reason}"))
}

fn invalid(status: u16, reason: &str) -> ClientError {
    ClientError::local(
        ErrorCode::CliResponseInvalid,
        format!("reason={reason} http_status={status}"),
    )
}
