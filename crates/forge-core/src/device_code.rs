//! The codes of a PC connection (plan 24 P1, ADR-0044 §1). Pure functions
//! only: no database, no clock.
//!
//! The primary flow is the browser loopback (an [`AuthCode`] redirected to
//! 127.0.0.1 / [::1] with an explicit port, bound to a PKCE S256 challenge);
//! the device code flow below is the fallback without a local browser.
//!
//! - The **device code** the PC holds while it polls: `fgd_<64 hex>` (256
//!   bits from the OS RNG). Only its SHA-256 is stored. Like a token secret
//!   it prints as `[redacted]` and is not `Serialize`.
//! - The **user code** a person types in the browser: 8 letters of
//!   [`USER_CODE_ALPHABET`] (20 consonants, RFC 8628 §6.1: no vowels, so it
//!   never spells a word, and no `0/O`, `1/I` confusion), shown as
//!   `XXXX-XXXX`. Input ignores case, `-` and white space.

use std::fmt;

use sha2::{Digest, Sha256};

use crate::token::{from_hex, to_hex, TokenError};

/// Literal prefix of every device code.
pub const DEVICE_CODE_PREFIX: &str = "fgd";
/// The device code's random bytes (256 bits).
pub const DEVICE_CODE_LEN: usize = 32;
/// The 20 letters a user code is drawn from.
pub const USER_CODE_ALPHABET: &[u8; 20] = b"BCDFGHJKLMNPQRSTVWXZ";
/// The letters of a user code.
pub const USER_CODE_LEN: usize = 8;

/// The device code. No `==` (compare only the stored hash).
#[derive(Clone)]
pub struct DeviceCode([u8; DEVICE_CODE_LEN]);

impl DeviceCode {
    /// The `fgd_<64 hex>` string, handed to the PC once.
    pub fn reveal(&self) -> String {
        format!("{DEVICE_CODE_PREFIX}_{}", to_hex(&self.0))
    }

    /// SHA-256 of the random bytes: what the database stores.
    pub fn sha256(&self) -> [u8; 32] {
        Sha256::digest(self.0).into()
    }
}

impl fmt::Debug for DeviceCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DeviceCode({DEVICE_CODE_PREFIX}_[redacted])")
    }
}

/// A fresh device code from the OS RNG.
pub fn generate_device_code() -> Result<DeviceCode, TokenError> {
    let mut bytes = [0u8; DEVICE_CODE_LEN];
    getrandom::getrandom(&mut bytes).map_err(|_| TokenError::Rng)?;
    Ok(DeviceCode(bytes))
}

/// Parse a presented device code. Never panics on any input.
pub fn parse_device_code(input: &str) -> Result<DeviceCode, TokenError> {
    let hex = input
        .strip_prefix(DEVICE_CODE_PREFIX)
        .and_then(|r| r.strip_prefix('_'))
        .ok_or(TokenError::Malformed)?;
    from_hex::<DEVICE_CODE_LEN>(hex)
        .map(DeviceCode)
        .ok_or(TokenError::Malformed)
}

/// A user code: exactly [`USER_CODE_LEN`] letters of [`USER_CODE_ALPHABET`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserCode(String);

impl UserCode {
    /// The 8 letters as stored (`BCDFGHJK`).
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The form shown to people: `BCDF-GHJK`.
    pub fn display(&self) -> String {
        let (a, b) = self.0.split_at(USER_CODE_LEN / 2);
        format!("{a}-{b}")
    }
}

/// A fresh user code, each letter uniform over the alphabet (rejection
/// sampling: bytes 240..=255 are drawn again, so no letter is favoured).
pub fn generate_user_code() -> Result<UserCode, TokenError> {
    // 256 - 256 % 20 = 240: the largest multiple of the alphabet below 256.
    const LIMIT: u8 = 240;
    let mut code = String::with_capacity(USER_CODE_LEN);
    let mut buf = [0u8; 16];
    while code.len() < USER_CODE_LEN {
        getrandom::getrandom(&mut buf).map_err(|_| TokenError::Rng)?;
        for b in buf {
            if code.len() == USER_CODE_LEN {
                break;
            }
            if b < LIMIT {
                let i = usize::from(b) % USER_CODE_ALPHABET.len();
                if let Some(c) = USER_CODE_ALPHABET.get(i) {
                    code.push(char::from(*c));
                }
            }
        }
    }
    Ok(UserCode(code))
}

/// A user code as a person typed it: case, `-` and white space are
/// ignored; anything else outside the alphabet, or another length, is
/// `Malformed`. Never panics.
pub fn parse_user_code(input: &str) -> Result<UserCode, TokenError> {
    let mut code = String::with_capacity(USER_CODE_LEN);
    for c in input.chars() {
        if c == '-' || c.is_whitespace() {
            continue;
        }
        let up = c.to_ascii_uppercase();
        if !up.is_ascii() || !USER_CODE_ALPHABET.contains(&(up as u8)) {
            return Err(TokenError::Malformed);
        }
        if code.len() == USER_CODE_LEN {
            return Err(TokenError::Malformed);
        }
        code.push(up);
    }
    if code.len() != USER_CODE_LEN {
        return Err(TokenError::Malformed);
    }
    Ok(UserCode(code))
}

// ── the browser loopback flow (the primary one, ADR-0044 §1) ──────────────

/// Literal prefix of every loopback authorization code.
pub const AUTH_CODE_PREFIX: &str = "fga";
/// The longest `state` echoed back to the PC.
pub const MAX_STATE_CHARS: usize = 128;

/// The one-time authorization code of the loopback flow: `fga_<64 hex>`
/// (256 bits), handed to the PC through the redirect to 127.0.0.1; only
/// its SHA-256 is stored. No `==`.
#[derive(Clone)]
pub struct AuthCode([u8; DEVICE_CODE_LEN]);

impl AuthCode {
    /// The `fga_<64 hex>` string, put in the redirect once.
    pub fn reveal(&self) -> String {
        format!("{AUTH_CODE_PREFIX}_{}", to_hex(&self.0))
    }

    /// SHA-256 of the random bytes: what the database stores.
    pub fn sha256(&self) -> [u8; 32] {
        Sha256::digest(self.0).into()
    }
}

impl fmt::Debug for AuthCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "AuthCode({AUTH_CODE_PREFIX}_[redacted])")
    }
}

/// A fresh authorization code from the OS RNG.
pub fn generate_auth_code() -> Result<AuthCode, TokenError> {
    let mut bytes = [0u8; DEVICE_CODE_LEN];
    getrandom::getrandom(&mut bytes).map_err(|_| TokenError::Rng)?;
    Ok(AuthCode(bytes))
}

/// Parse a presented authorization code. Never panics on any input.
pub fn parse_auth_code(input: &str) -> Result<AuthCode, TokenError> {
    let hex = input
        .strip_prefix(AUTH_CODE_PREFIX)
        .and_then(|r| r.strip_prefix('_'))
        .ok_or(TokenError::Malformed)?;
    from_hex::<DEVICE_CODE_LEN>(hex)
        .map(AuthCode)
        .ok_or(TokenError::Malformed)
}

/// An RFC 7636 S256 code challenge: 43 characters of base64url without
/// padding (a SHA-256).
pub fn is_code_challenge(s: &str) -> bool {
    s.len() == 43
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Whether `verifier` (RFC 7636 §4.1: 43..=128 of `[A-Za-z0-9-._~]`)
/// hashes to `challenge` (S256), compared in constant time. A malformed
/// verifier never matches.
pub fn pkce_matches(verifier: &str, challenge: &str) -> bool {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;
    use subtle::ConstantTimeEq;
    let shaped = (43..=128).contains(&verifier.len())
        && verifier
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'));
    if !shaped {
        return false;
    }
    let computed = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    computed.as_bytes().ct_eq(challenge.as_bytes()).into()
}

/// The loopback addresses a redirect may go to — never another host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopbackHost {
    V4,
    V6,
}

impl LoopbackHost {
    /// As stored and as written in the URL authority.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::V4 => "127.0.0.1",
            Self::V6 => "[::1]",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "127.0.0.1" => Some(Self::V4),
            "[::1]" => Some(Self::V6),
            _ => None,
        }
    }
}

/// A redirect port: explicit and unprivileged (1024..=65535).
pub fn is_redirect_port(port: u16) -> bool {
    port >= 1024
}

/// The client's `state`: 1..=128 characters of `[A-Za-z0-9-._~]`, so it
/// goes into the redirect unchanged (no escaping, nothing injected).
pub fn is_state(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_STATE_CHARS
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'))
}

/// `http://<loopback>:<port>/callback?code=<code>&state=<state>` — the only
/// redirect the loopback flow makes. `None` for a port or state the rules
/// above refuse.
pub fn loopback_redirect(
    host: LoopbackHost,
    port: u16,
    code: &AuthCode,
    state: &str,
) -> Option<String> {
    if !is_redirect_port(port) || !is_state(state) {
        return None;
    }
    Some(format!(
        "http://{}:{port}/callback?code={}&state={state}",
        host.as_str(),
        code.reveal()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_redirect_goes_only_to_the_loopback_with_an_explicit_port() {
        let code = generate_auth_code().expect("rng");
        let url = loopback_redirect(LoopbackHost::V4, 53_682, &code, "s-1").expect("url");
        assert!(
            url.starts_with("http://127.0.0.1:53682/callback?code=fga_"),
            "{url}"
        );
        assert!(url.ends_with("&state=s-1"));
        let v6 = loopback_redirect(LoopbackHost::V6, 53_682, &code, "s").expect("url");
        assert!(v6.starts_with("http://[::1]:53682/"));
        assert_eq!(loopback_redirect(LoopbackHost::V4, 80, &code, "s"), None);
        assert_eq!(
            loopback_redirect(LoopbackHost::V4, 5000, &code, "a&b=c"),
            None
        );
        assert_eq!(loopback_redirect(LoopbackHost::V4, 5000, &code, ""), None);
        assert_eq!(LoopbackHost::parse("localhost"), None);
        assert_eq!(LoopbackHost::parse("evil.example"), None);
        let parsed = parse_auth_code(&code.reveal()).expect("parse");
        assert_eq!(parsed.sha256(), code.sha256());
    }

    #[test]
    fn pkce_s256_matches_rfc_7636_appendix_b() {
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let challenge = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
        assert!(is_code_challenge(challenge));
        assert!(pkce_matches(verifier, challenge));
        assert!(!pkce_matches(
            "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXK",
            challenge
        ));
        assert!(!pkce_matches("short", challenge));
    }

    #[test]
    fn device_code_round_trips_and_hides_its_value() {
        let code = generate_device_code().expect("rng");
        let shown = code.reveal();
        assert!(
            shown.starts_with("fgd_") && shown.len() == 4 + 64,
            "{shown}"
        );
        let parsed = parse_device_code(&shown).expect("parse");
        assert_eq!(parsed.sha256(), code.sha256());
        assert!(!format!("{code:?}").contains(&shown[4..]));
    }

    #[test]
    fn malformed_device_codes_are_refused() {
        for bad in [
            "",
            "fgd_",
            "fgp_00",
            &format!("fgd_{}", "0".repeat(63)),
            &format!("fgd_{}", "G".repeat(64)),
            &format!("fgd_{}", "A".repeat(64)),
        ] {
            assert_eq!(
                parse_device_code(bad).err(),
                Some(TokenError::Malformed),
                "{bad}"
            );
        }
    }

    #[test]
    fn user_codes_use_only_the_alphabet() {
        for _ in 0..200 {
            let code = generate_user_code().expect("rng");
            assert_eq!(code.as_str().len(), USER_CODE_LEN);
            assert!(code
                .as_str()
                .bytes()
                .all(|b| USER_CODE_ALPHABET.contains(&b)));
        }
    }

    #[test]
    fn typed_user_codes_ignore_case_dashes_and_spaces() {
        let code = parse_user_code(" bcdf-ghjk ").expect("parse");
        assert_eq!(code.as_str(), "BCDFGHJK");
        assert_eq!(code.display(), "BCDF-GHJK");
        for bad in [
            "BCDF-GHJ",
            "BCDF-GHJKL",
            "ABCD-EFGH",
            "BCDF-GHJ1",
            "ＢCDFGHJK",
        ] {
            assert!(parse_user_code(bad).is_err(), "{bad}");
        }
    }
}
