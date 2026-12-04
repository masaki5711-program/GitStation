//! The one-line installer of the `gstn` CLI (`ClientInstallerRead`, public,
//! ADR-0042, runbook cli-distribution):
//!
//! - `GET /-/gstn/install.ps1` — Windows PowerShell 5.1+
//!   (`irm <base>/-/gstn/install.ps1 | iex`);
//! - `GET /-/gstn/install.sh` — Linux x86_64
//!   (`curl -fsSL <base>/-/gstn/install.sh | sh`).
//!
//! Each answer is a template from `crates/forge-web/installer/` with the
//! server's public base URL (`web.base_url`'s origin) written in, as
//! `text/plain; charset=utf-8`. The body is the same for every caller and
//! holds no secret: the script asks the person for a `read_api` token and
//! fetches the binary through `ClientDownload` with it. The origin is
//! checked against a closed character set before it is written into a
//! script (`FG-WEB-0014 reason=base_url_unsafe`); without a base URL the
//! answer is `FG-WEB-0014 reason=base_url_unset`.

use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use forge_auth::InstanceCtx;
use forge_errors::{ErrorCode, ForgeError};

use crate::app::AppState;
use crate::registry::Dispatched;

/// `GET` the Windows installer.
pub const PS1: &str = "/-/gstn/install.ps1";
/// `GET` the Linux installer.
pub const SH: &str = "/-/gstn/install.sh";

/// The placeholder each template carries where the base URL goes.
pub const PLACEHOLDER: &str = "__GSTN_BASE_URL__";

/// The PowerShell template (as committed; LF line ends).
pub const PS1_TEMPLATE: &str = include_str!("../../installer/install.ps1");
/// The POSIX sh template.
pub const SH_TEMPLATE: &str = include_str!("../../installer/install.sh");

/// Which script.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Script {
    Ps1,
    Sh,
}

impl Script {
    fn name(self) -> &'static str {
        match self {
            Script::Ps1 => "ps1",
            Script::Sh => "sh",
        }
    }

    fn template(self) -> &'static str {
        match self {
            Script::Ps1 => PS1_TEMPLATE,
            Script::Sh => SH_TEMPLATE,
        }
    }
}

fn unavailable(script: Script, reason: &'static str) -> ForgeError {
    ForgeError::new(ErrorCode::ClientInstallerUnavailable)
        .with_context("reason", reason)
        .with_context("script", script.name())
}

/// Whether `origin` may be written into a script: `http://` or `https://`
/// and then only host / port characters (no quote, space, `$`, backtick,
/// `;`, newline — nothing PowerShell or sh would interpret inside a
/// single-quoted string or a double-quoted TOML value).
pub fn origin_is_safe(origin: &str) -> bool {
    let rest = origin
        .strip_prefix("https://")
        .or_else(|| origin.strip_prefix("http://"));
    match rest {
        Some(r) => {
            !r.is_empty()
                && r.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".-:[]".contains(&b))
        }
        None => false,
    }
}

/// The script with `origin` written in (line ends normalised to LF).
pub fn render(script: Script, origin: Option<&str>) -> Result<String, ForgeError> {
    let origin = origin.ok_or_else(|| unavailable(script, "base_url_unset"))?;
    if !origin_is_safe(origin) {
        return Err(unavailable(script, "base_url_unsafe"));
    }
    Ok(script
        .template()
        .replace("\r\n", "\n")
        .replace(PLACEHOLDER, origin))
}

async fn serve(state: AppState, request: Dispatched<InstanceCtx>, script: Script) -> Response {
    match render(script, state.web_origin.as_deref()) {
        Ok(body) => {
            let mut res = (StatusCode::OK, body).into_response();
            let headers = res.headers_mut();
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            );
            // Always the current script (the base URL or the steps may change).
            headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            res
        }
        Err(e) => request.ctx().fail(e).into_response(),
    }
}

/// `GET /-/gstn/install.ps1` → `200` the PowerShell script.
pub async fn ps1(state: AppState, request: Dispatched<InstanceCtx>) -> Response {
    serve(state, request, Script::Ps1).await
}

/// `GET /-/gstn/install.sh` → `200` the sh script.
pub async fn sh(state: AppState, request: Dispatched<InstanceCtx>) -> Response {
    serve(state, request, Script::Sh).await
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "https://git.example.internal";

    #[test]
    fn templates_carry_the_placeholder_and_render_the_base_url() {
        for s in [Script::Ps1, Script::Sh] {
            assert!(s.template().contains(PLACEHOLDER), "{s:?}");
            let body = render(s, Some(BASE)).expect("renders");
            assert!(!body.contains(PLACEHOLDER), "{s:?}");
            assert!(body.contains(BASE), "{s:?}");
            assert!(!body.contains('\r'), "{s:?}: LF only");
        }
    }

    #[test]
    fn an_installer_without_a_base_url_is_unavailable() {
        let e = render(Script::Ps1, None).expect_err("no base url");
        assert_eq!(e.code(), ErrorCode::ClientInstallerUnavailable);
        assert_eq!(e.code().id(), "FG-WEB-0014");
        let e = render(Script::Sh, Some("https://x'; rm -rf ~; '")).expect_err("unsafe");
        assert_eq!(e.code(), ErrorCode::ClientInstallerUnavailable);
    }

    #[test]
    fn only_plain_origins_are_safe() {
        for ok in [
            "https://git.example.internal",
            "http://10.0.0.5:3306",
            "https://[fd00::1]:8443",
            "http://localhost:8080",
        ] {
            assert!(origin_is_safe(ok), "{ok}");
        }
        for bad in [
            "",
            "https://",
            "ftp://x",
            "https://x/path",
            "https://x'y",
            "https://x\"y",
            "https://x$(id)",
            "https://x`id`",
            "https://x y",
            "https://x;y",
            "https://x\ny",
            "https://x@y",
        ] {
            assert!(!origin_is_safe(bad), "{bad:?}");
        }
    }

    /// The secret-handling properties of the templates (ADR-0042): the token
    /// is read without echo, only ever given on stdin or in a header read
    /// from stdin, never in argv, and both checksums are compared.
    #[test]
    fn the_ps1_template_keeps_the_token_off_argv_and_disk_and_checks_the_sha() {
        let t = PS1_TEMPLATE;
        assert!(t.contains("Read-Host -AsSecureString"));
        assert!(t.contains("ZeroFreeBSTR"));
        assert!(t.contains("$state.Token | & $exe auth login --with-token"));
        assert!(t.contains("Get-FileHash -LiteralPath $tmp -Algorithm SHA256"));
        assert!(t.contains("X-Checksum-Sha256"));
        assert!(t.contains("'/api/v1/clients'"));
        assert!(t.contains("MaximumRedirection = 0"));
        assert!(t.contains("auth git-credential --install"));
        assert!(t.contains("auth status"));
        // Plan 24 P4: the PC is connected last; a failure there only warns.
        assert!(t.contains("& $exe setup"));
        assert!(t.contains("allow_http = true"));
        assert!(t.contains(".bak-"));
        assert!(t.contains("[System.IO.File]::Replace("));
        // A failed request's error record holds the Authorization header:
        // every record the run added to $Error is dropped (review HIGH).
        assert!(t.contains("$Error.RemoveAt(0)"));
        assert!(t.contains("[object]::ReferenceEquals($Error[0], $errorMark)"));
        assert!(t.contains("$env:GSTN_TOKEN"));
        // Never in a session-wide scope (under `iex` that is the user's shell).
        assert!(!t.contains("$global:"));
        assert!(!t.contains("$script:"));
        // The token never goes to a file, an argument, or the screen.
        for line in t.lines().filter(|l| l.contains("Token")) {
            let l = line.trim();
            assert!(!l.contains("Out-File") && !l.contains("Set-Content"), "{l}");
            assert!(!l.contains("--token"), "{l}");
            assert!(!l.starts_with("Write-"), "{l}");
        }
        assert!(!t.contains("ConvertFrom-SecureString"));
        assert!(!t.contains("-AsPlainText"));
    }

    #[test]
    fn the_sh_template_keeps_the_token_off_argv_and_disk_and_checks_the_sha() {
        let t = SH_TEMPLATE;
        assert!(t.starts_with("#!/bin/sh\n"));
        assert!(t.contains("stty -echo </dev/tty"));
        assert!(t.contains("read -r gstn_tok </dev/tty"));
        // curl reads the header from stdin (never `-H "…$gstn_tok"`), and
        // `-q` first so no ~/.curlrc can turn redirects or TLS checks back on.
        assert!(t.contains("curl -q --config -"));
        assert!(t.contains("printf '%s\\n' \"$gstn_tok\" | \"$exe\" auth login --with-token"));
        // A token in the environment is not passed on to curl / gstn.
        assert!(t.contains("unset GSTN_TOKEN"));
        // Other settings survive a host change.
        assert!(t.contains("grep -Ev '^[[:space:]]*(host|allow_http)[[:space:]]*='"));
        assert!(t.contains("sha256_of"));
        assert!(t.contains("X-Checksum-Sha256") || t.contains("[Xx]-[Cc]hecksum-[Ss]ha256"));
        assert!(t.contains("/api/v1/clients"));
        assert!(t.contains("allow_http = true"));
        assert!(t.contains(".bak-"));
        // Plan 24 P4: the PC is connected last; a failure there only warns.
        assert!(t.contains("\"$exe\" setup ||"));
        for line in t.lines().filter(|l| l.contains("gstn_tok")) {
            let l = line.trim();
            assert!(!l.contains("-H ") && !l.contains("--header"), "{l}");
            assert!(!l.contains(">") || l.contains("</dev/tty"), "{l}");
            assert!(!l.contains("echo \"$gstn_tok"), "{l}");
            assert!(!l.starts_with("export"), "{l}");
        }
        assert!(!t.contains("curl -L") && !t.contains("--location"));
    }
}
