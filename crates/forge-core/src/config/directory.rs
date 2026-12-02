//! `[auth.directory]`: pre-provisioning the people the PFS portal's user
//! management grants GitStation, before they ever sign in (ADR-0021
//! amendment 2026-12-02). The worker task `directory_sync` reads
//! `GET {members_url}/api/v1/apps/{app_code}/members` of the PFS
//! identity-api with the sign-in client's client-credentials token and
//! links or creates the users by the sign-in's own rules.
//!
//! | key | default | rule |
//! |---|---|---|
//! | `auth.directory.enabled` | `false` | the worker runs the task; needs `auth.oidc` with `claims_source = access_token` (the link is by the employee number alone, as at the sign-in) |
//! | `auth.directory.members_url` | — | required when enabled; the identity-api's base `https://host[:port][/path]` (no query, user or fragment); `http` only to a loopback host or a single-label host name (a container on a Docker network shared on the same host, e.g. `http://identity-api:8080`) — never a dotted name or another address (`insecure_http`) |
//! | `auth.directory.ca_file` | — | absolute path of the PEM roots that verify an `https` base; required for it, refused for `http` (no public roots) |
//! | `auth.directory.app_code` | `auth.oidc.client_id` | the portal's app code whose members are read; `[A-Za-z0-9._-]{1,64}` |
//! | `auth.directory.interval_secs` | 600 | between two runs; 60 ..= 86 400 |
//! | `auth.directory.timeout_ms` | 5 000 | one page, connect and answer; 500 ..= 30 000 |
//!
//! Every problem is `FG-SYS-0002` with `config_key` and `reason`.

use std::path::PathBuf;
use std::time::Duration;

use forge_errors::ForgeError;

use super::{invalid, unsigned};

pub(super) const ENABLED_KEY: &str = "auth.directory.enabled";
const URL_KEY: &str = "auth.directory.members_url";
const CA_KEY: &str = "auth.directory.ca_file";
const APP_KEY: &str = "auth.directory.app_code";
const INTERVAL_KEY: &str = "auth.directory.interval_secs";
const TIMEOUT_KEY: &str = "auth.directory.timeout_ms";

/// `[auth.directory]` as loaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryConfig {
    pub enabled: bool,
    /// The base without a trailing slash (`Some` whenever `enabled`).
    pub members_url: Option<String>,
    pub ca_file: Option<PathBuf>,
    /// `None`: `auth.oidc.client_id` ([`DirectoryConfig::app_code_or`]).
    pub app_code: Option<String>,
    pub interval: Duration,
    pub timeout: Duration,
}

impl Default for DirectoryConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            members_url: None,
            ca_file: None,
            app_code: None,
            interval: Duration::from_secs(600),
            timeout: Duration::from_millis(5_000),
        }
    }
}

fn text<'a>(
    get: &impl Fn(&str) -> Option<&'a str>,
    key: &'static str,
) -> Result<Option<&'a str>, ForgeError> {
    match get(key).map(str::trim) {
        Some("") => Err(invalid(key, "empty")),
        other => Ok(other),
    }
}

fn flag<'a>(get: &impl Fn(&str) -> Option<&'a str>, key: &'static str) -> Result<bool, ForgeError> {
    match text(get, key)? {
        None | Some("false") => Ok(false),
        Some("true") => Ok(true),
        Some(_) => Err(invalid(key, "invalid")),
    }
}

fn ranged<'a>(
    get: &impl Fn(&str) -> Option<&'a str>,
    key: &'static str,
    default: u32,
    (min, max): (u32, u32),
) -> Result<u64, ForgeError> {
    let n = unsigned(get, key, default)?;
    if n < min {
        return Err(invalid(key, "below_min"));
    }
    if n > max {
        return Err(invalid(key, "above_max"));
    }
    Ok(u64::from(n))
}

/// A portal app code: 1..=64 of `[A-Za-z0-9._-]`.
fn valid_app_code(code: &str) -> bool {
    (1..=64).contains(&code.len())
        && code
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// Where plain `http` is allowed: a loopback address, or a single-label
/// host name — a container reached by its name on a Docker network shared
/// on the same host (the traffic never leaves the host). A dotted name or
/// any other address is a network hop and needs `https`.
fn http_allowed(host: &url::Host<&str>) -> bool {
    match host {
        url::Host::Ipv4(ip) => ip.is_loopback(),
        url::Host::Ipv6(ip) => ip.is_loopback(),
        url::Host::Domain(name) => {
            !name.is_empty()
                && !name.contains('.')
                && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && !name.bytes().all(|b| b.is_ascii_digit())
        }
    }
}

/// The identity-api's base: `https://host[:port][/path]` (or `http` to a
/// loopback or single-label host, [`http_allowed`]); no query, fragment
/// or user info. Returned without a trailing slash; `true` for `https`.
fn members_base(raw: &str) -> Result<(String, bool), &'static str> {
    if raw.len() > 512 {
        return Err("invalid");
    }
    let url = url::Url::parse(raw).map_err(|_| "invalid")?;
    let host = url.host().ok_or("invalid")?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err("has_user_info");
    }
    if url.query().is_some() || url.fragment().is_some() || raw.contains(['?', '#']) {
        return Err("has_query");
    }
    let https = match url.scheme() {
        "https" => true,
        "http" if http_allowed(&host) => false,
        "http" => return Err("insecure_http"),
        _ => return Err("scheme"),
    };
    let base = url.as_str().trim_end_matches('/').to_owned();
    Ok((base, https))
}

impl DirectoryConfig {
    pub(super) fn load<'a>(get: impl Fn(&str) -> Option<&'a str>) -> Result<Self, ForgeError> {
        let enabled = flag(&get, ENABLED_KEY)?;
        let base = text(&get, URL_KEY)?
            .map(|raw| members_base(raw).map_err(|reason| invalid(URL_KEY, reason)))
            .transpose()?;
        let ca_file = match text(&get, CA_KEY)? {
            Some(p) if !std::path::Path::new(p).is_absolute() => {
                return Err(invalid(CA_KEY, "not_absolute"));
            }
            other => other.map(PathBuf::from),
        };
        let app_code = match text(&get, APP_KEY)? {
            Some(code) if valid_app_code(code) => Some(code.to_owned()),
            Some(_) => return Err(invalid(APP_KEY, "invalid")),
            None => None,
        };
        let interval = Duration::from_secs(ranged(&get, INTERVAL_KEY, 600, (60, 86_400))?);
        let timeout = Duration::from_millis(ranged(&get, TIMEOUT_KEY, 5_000, (500, 30_000))?);
        match &base {
            Some((_, true)) if ca_file.is_none() && enabled => {
                return Err(invalid(CA_KEY, "ca_required"));
            }
            Some((_, false)) if ca_file.is_some() => {
                return Err(invalid(CA_KEY, "ca_not_allowed"));
            }
            None if enabled => return Err(invalid(URL_KEY, "missing")),
            _ => {}
        }
        Ok(Self {
            enabled,
            members_url: base.map(|(url, _)| url),
            ca_file,
            app_code,
            interval,
            timeout,
        })
    }

    /// The app code whose members are read: `auth.directory.app_code`, or
    /// the sign-in client's id.
    pub fn app_code_or<'a>(&'a self, client_id: &'a str) -> &'a str {
        self.app_code.as_deref().unwrap_or(client_id)
    }

    /// The content of `auth.directory.ca_file` (`None` without one); an
    /// unreadable file is `FG-SYS-0002` (the worker's start stops).
    pub fn ca_pem(&self) -> Result<Option<Vec<u8>>, ForgeError> {
        self.ca_file
            .as_deref()
            .map(|path| {
                std::fs::read(path).map_err(|e| {
                    invalid(CA_KEY, "unreadable")
                        .with_context("path", path.display())
                        .with_source(e)
                })
            })
            .transpose()
    }

    /// The rule across sections: the task links by the employee number
    /// alone, which the sign-in does only with `claims_source =
    /// access_token`; and it needs the sign-in client's token.
    pub(super) fn check_oidc(&self, oidc: Option<&super::OidcConfig>) -> Result<(), ForgeError> {
        if !self.enabled {
            return Ok(());
        }
        match oidc {
            None => Err(invalid(ENABLED_KEY, "needs_auth_oidc")),
            Some(o) if o.claims_source != super::OidcClaimsSource::AccessToken => {
                Err(invalid(ENABLED_KEY, "needs_access_token_claims"))
            }
            Some(_) => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use forge_errors::ErrorCode;

    use super::*;

    fn load(pairs: &[(&str, &str)]) -> Result<DirectoryConfig, ForgeError> {
        let map: BTreeMap<&str, &str> = pairs.iter().copied().collect();
        DirectoryConfig::load(|k| map.get(k).copied())
    }

    fn reason(pairs: &[(&str, &str)]) -> String {
        let err = load(pairs).expect_err("refused");
        assert_eq!(err.code(), ErrorCode::ConfigInvalid);
        err.to_string()
    }

    fn ca_path() -> &'static str {
        if cfg!(windows) {
            "C:\\forge\\identity-ca.pem"
        } else {
            "/etc/forge/identity-ca.pem"
        }
    }

    #[test]
    fn the_directory_is_off_by_default() {
        let cfg = load(&[]).expect("defaults");
        assert_eq!(cfg, DirectoryConfig::default());
        assert_eq!(cfg.interval, Duration::from_secs(600));
        assert_eq!(cfg.timeout, Duration::from_secs(5));
        assert_eq!(cfg.app_code_or("gitstation"), "gitstation");
        cfg.check_oidc(None).expect("off needs nothing");
    }

    #[test]
    fn the_directory_keys_are_read_and_bounded() {
        let cfg = load(&[
            (ENABLED_KEY, "true"),
            (URL_KEY, "https://identity.example.test:8443/identity/"),
            (CA_KEY, ca_path()),
            (APP_KEY, "gitstation-trial"),
            (INTERVAL_KEY, "60"),
            (TIMEOUT_KEY, "30000"),
        ])
        .expect("set");
        assert!(cfg.enabled);
        assert_eq!(
            cfg.members_url.as_deref(),
            Some("https://identity.example.test:8443/identity")
        );
        assert_eq!(cfg.app_code_or("gitstation"), "gitstation-trial");
        assert_eq!(cfg.interval, Duration::from_secs(60));
        assert_eq!(cfg.timeout, Duration::from_secs(30));
        assert!(reason(&[(ENABLED_KEY, "yes")]).contains("reason=invalid"));
        assert!(reason(&[(ENABLED_KEY, "true")]).contains("auth.directory.members_url"));
        assert!(reason(&[(INTERVAL_KEY, "59")]).contains("below_min"));
        assert!(reason(&[(INTERVAL_KEY, "86401")]).contains("above_max"));
        assert!(reason(&[(TIMEOUT_KEY, "499")]).contains("below_min"));
        assert!(reason(&[(TIMEOUT_KEY, "30001")]).contains("above_max"));
        assert!(reason(&[(APP_KEY, "a b")]).contains("auth.directory.app_code"));
        assert!(reason(&[(CA_KEY, "relative.pem")]).contains("not_absolute"));
        assert!(reason(&[(URL_KEY, "")]).contains("reason=empty"));
    }

    #[test]
    fn the_members_url_follows_the_http_rules() {
        // https needs the operator's CA when on.
        assert!(reason(&[
            (ENABLED_KEY, "true"),
            (URL_KEY, "https://identity.example.test")
        ])
        .contains("ca_required"));
        // Plain http: a loopback address, or a single-label container name
        // on a Docker network shared on the same host (the trial).
        for ok in [
            "http://127.0.0.1:4200",
            "http://[::1]:4200",
            "http://localhost:4200",
            "http://identity-api:8080",
        ] {
            let cfg = load(&[(ENABLED_KEY, "true"), (URL_KEY, ok)]).expect(ok);
            assert_eq!(cfg.members_url.as_deref(), Some(ok));
        }
        // Anything that leaves the host needs https: a dotted name, a LAN
        // or public address (the old opt-in key is gone: an unknown key).
        for bad in [
            "http://identity.example.test:4200",
            "http://identity-api.local:8080",
            "http://192.0.2.10:4200",
            "http://10.0.0.5",
            "http://[2001:db8::1]:4200",
        ] {
            assert!(reason(&[(URL_KEY, bad)]).contains("insecure_http"), "{bad}");
        }
        assert!(
            reason(&[(URL_KEY, "http://127.0.0.1:4200"), (CA_KEY, ca_path())])
                .contains("ca_not_allowed")
        );
        for (bad, why) in [
            ("identity.example.test", "reason=invalid"),
            ("ftp://identity.example.test", "reason=scheme"),
            ("https://u:p@identity.example.test", "has_user_info"),
            ("https://identity.example.test/?x=1", "has_query"),
            ("https://identity.example.test/#f", "has_query"),
        ] {
            assert!(reason(&[(URL_KEY, bad)]).contains(why), "{bad}");
        }
    }
}
