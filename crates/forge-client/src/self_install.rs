//! Double-click install of `gstn.exe` (Windows; FG-CLI-0020).
//!
//! A person who downloads `gstn.exe` from the server's /-/cli page and
//! double-clicks it gets the same result as the one-line PowerShell
//! installer (`crates/forge-web/installer/install.ps1`, ADR-0042): the exe
//! is copied to `%LOCALAPPDATA%\Programs\gstn\gstn.exe` (a previous one is
//! replaced; a backup `gstn.exe.old-<n>` stays only while it is in use), that
//! folder is added to the user PATH, `config.toml` gets the server's `host`
//! (and `allow_http = true` for a plain-http server that is not loopback),
//! and `gstn setup` (the browser approval) can follow at once.
//!
//! When it runs: on Windows, with no arguments, on a console (stdin and
//! stdout are terminals), and only when the running exe is not the installed
//! copy ([`should_self_install`]); `gstn install` runs the same flow from a
//! terminal. On any other platform `gstn install` refuses
//! (`reason=not_windows`): Linux has `install.sh`.
//!
//! The server comes from the download's Mark-of-the-Web: the
//! `Zone.Identifier` stream's `HostUrl=` (untrusted text: capped, and only a
//! URL whose path is exactly [`DOWNLOAD_PATH`] counts), else the `host` of
//! an existing `config.toml`, else what the person types. It is always shown
//! and confirmed with Enter. No unsafe code and no FFI: the PATH is changed
//! by `powershell.exe` with a fixed script; the folder reaches it through an
//! environment variable, never through the script text.

use crate::app::{EnvFn, Io};
use crate::config::{config_dir, file_host, host_key, parse_host};
use crate::error::{ClientError, Result};
use forge_errors::ErrorCode;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use url::Url;

/// The only download path whose Mark-of-the-Web names the server.
pub const DOWNLOAD_PATH: &str = "/api/v1/clients/gstn/windows-x86_64/binary";
/// A real `Zone.Identifier` is a few hundred bytes; more is not one.
pub const MAX_ZONE_BYTES: u64 = 8 * 1024;
/// The PowerShell step that edits the user PATH.
pub const POWERSHELL_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_LINE_BYTES: usize = 2048;
const URL_ATTEMPTS: usize = 3;
const MAX_BACKUPS: u32 = 999;
const EXE_NAME: &str = "gstn.exe";

/// Exit status of [`ADD_PATH_SCRIPT`] when it added the folder.
const PS_ADDED: i32 = 10;

/// Mirrors `Add-GstnUserPath` of install.ps1. The folder comes from
/// `$env:GSTN_INSTALL_DIR` (never spliced into this text). Exit 0: already
/// on the PATH; 10: added; anything else: failed.
pub const ADD_PATH_SCRIPT: &str = r"$ErrorActionPreference = 'Stop'
$Dir = $env:GSTN_INSTALL_DIR
if ([string]::IsNullOrEmpty($Dir)) { exit 3 }
$key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
if ($null -eq $key) { exit 4 }
$added = $false
try {
    $raw = [string]$key.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
    $parts = @($raw -split ';' | Where-Object { $_ -ne '' })
    $present = $false
    foreach ($p in $parts) {
        $expanded = [System.Environment]::ExpandEnvironmentVariables($p).TrimEnd('\')
        if ($expanded -ieq $Dir.TrimEnd('\')) { $present = $true }
    }
    if (-not $present) {
        $key.SetValue('Path', ((@($parts) + $Dir) -join ';'), [Microsoft.Win32.RegistryValueKind]::ExpandString)
        [System.Environment]::SetEnvironmentVariable('GSTN_INSTALLER_NOTIFY', $null, 'User')
        $added = $true
    }
} finally {
    $key.Close()
}
if ($added) { exit 10 }
exit 0
";

fn fail(reason: impl Into<String>) -> ClientError {
    ClientError::local(
        ErrorCode::CliSelfInstallFailed,
        format!("reason={}", reason.into()),
    )
}

// ── the decision ───────────────────────────────────────────────────────

/// `%LOCALAPPDATA%\Programs\gstn` (install.ps1's folder).
pub fn install_dir(env: EnvFn<'_>) -> Result<PathBuf> {
    env("LOCALAPPDATA")
        .filter(|d| !d.trim().is_empty())
        .map(|d| PathBuf::from(d).join("Programs").join("gstn"))
        .ok_or_else(|| fail("no_localappdata"))
}

/// The same file, by canonical path (a missing file is never the same).
pub fn is_same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(x), Ok(y)) => x == y,
        (Err(_), _) | (_, Err(_)) => false,
    }
}

/// A double-click: Windows, no arguments, a console, and not the installed
/// copy (that one keeps printing the help, as before).
pub fn should_self_install(
    args: &[String],
    windows: bool,
    interactive: bool,
    exe: &Path,
    installed: &Path,
) -> bool {
    windows && interactive && args.len() <= 1 && !is_same_file(exe, installed)
}

// ── the server from the Mark-of-the-Web ────────────────────────────────

/// What reading the `Zone.Identifier` stream gave.
#[derive(Debug, PartialEq, Eq)]
pub enum ZoneText {
    Missing,
    TooLarge,
    Unreadable(std::io::ErrorKind),
    Text(String),
}

/// Read at most [`MAX_ZONE_BYTES`] of `path` (larger is refused, never cut).
pub fn read_capped(path: &Path) -> ZoneText {
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return ZoneText::Missing,
        Err(e) => return ZoneText::Unreadable(e.kind()),
    };
    let mut buf = Vec::new();
    if let Err(e) = file.take(MAX_ZONE_BYTES + 1).read_to_end(&mut buf) {
        return ZoneText::Unreadable(e.kind());
    }
    if buf.len() as u64 > MAX_ZONE_BYTES {
        return ZoneText::TooLarge;
    }
    match String::from_utf8(buf) {
        Ok(t) => ZoneText::Text(t),
        Err(_) => ZoneText::Unreadable(std::io::ErrorKind::InvalidData),
    }
}

/// `<exe>:Zone.Identifier`, the alternate data stream Windows writes on a
/// downloaded file.
pub fn zone_identifier_path(exe: &Path) -> PathBuf {
    let mut s = exe.as_os_str().to_os_string();
    s.push(":Zone.Identifier");
    PathBuf::from(s)
}

/// The server's origin from a `Zone.Identifier` text: `HostUrl=` must be an
/// http(s) URL without credentials, query or fragment, whose path is
/// exactly [`DOWNLOAD_PATH`]; the result passes [`parse_host`].
pub fn server_from_zone_identifier(text: &str) -> Option<Url> {
    let raw = text
        .trim_start_matches('\u{feff}')
        .lines()
        .find_map(|l| l.trim().strip_prefix("HostUrl="))?;
    let url = Url::parse(raw.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != DOWNLOAD_PATH
    {
        return None;
    }
    let origin = url.origin();
    if !origin.is_tuple() {
        return None;
    }
    parse_host(&origin.ascii_serialization(), true).ok()
}

// ── placing the exe ────────────────────────────────────────────────────

/// `gstn.exe.old-<n>`.
pub fn backup_path(target: &Path, n: u32) -> PathBuf {
    let mut s = target.as_os_str().to_os_string();
    s.push(format!(".old-{n}"));
    PathBuf::from(s)
}

/// The first `gstn.exe.old-<n>` that does not exist yet (an earlier one may
/// still be held by a running gstn).
pub fn next_backup(target: &Path) -> Result<PathBuf> {
    (1..=MAX_BACKUPS)
        .map(|n| backup_path(target, n))
        .find(|p| !p.exists())
        .ok_or_else(|| fail("backup_names_exhausted"))
}

fn is_locked(e: &std::io::Error) -> bool {
    // 32 ERROR_SHARING_VIOLATION, 33 ERROR_LOCK_VIOLATION; a running exe
    // refuses to be replaced with "access denied".
    matches!(e.raw_os_error(), Some(32 | 33)) || e.kind() == std::io::ErrorKind::PermissionDenied
}

/// Where the exe went.
#[derive(Debug, PartialEq, Eq)]
pub struct Placed {
    pub target: PathBuf,
    /// The previous exe's backup, kept only when it could not be removed.
    pub kept_backup: Option<PathBuf>,
    /// The previous exe was replaced.
    pub replaced: bool,
    /// The download's Mark-of-the-Web could not be taken off the copy.
    pub mark_kept: bool,
}

/// Why [`place_exe`] stopped: the kind decides what the person is told.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaceFailureKind {
    /// The installed gstn.exe is in use (a running gstn).
    Locked,
    Other,
}

/// A failed [`place_exe`]: its kind and the FG-CLI-0020 error.
#[derive(Debug)]
pub struct PlaceFailure {
    pub kind: PlaceFailureKind,
    pub error: ClientError,
}

impl From<ClientError> for PlaceFailure {
    fn from(error: ClientError) -> Self {
        Self {
            kind: PlaceFailureKind::Other,
            error,
        }
    }
}

fn locked(error: ClientError) -> PlaceFailure {
    PlaceFailure {
        kind: PlaceFailureKind::Locked,
        error,
    }
}

/// Copy `src` to `<dir>\gstn.exe` beside it first, then swap it in.
pub fn place_exe(src: &Path, dir: &Path) -> std::result::Result<Placed, PlaceFailure> {
    std::fs::create_dir_all(dir)
        .map_err(|e| fail(format!("install_dir_unwritable kind={:?}", e.kind())))?;
    let target = dir.join(EXE_NAME);
    let tmp = dir.join(format!("{EXE_NAME}.download-{}", std::process::id()));
    if let Err(e) = std::fs::copy(src, &tmp) {
        return Err(with_cleanup(fail(format!("copy_failed kind={:?}", e.kind())), &tmp).into());
    }
    // CopyFile carries the Mark-of-the-Web along; the installed copy does
    // without it, as install.ps1's download does.
    // A mark that stays is harmless (Windows may ask once before the
    // first run) and is reported.
    let mark_kept = match std::fs::remove_file(zone_identifier_path(&tmp)) {
        Ok(()) => false,
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    };
    let mut backup = None;
    if target.exists() {
        let b = next_backup(&target).map_err(|e| with_cleanup(e, &tmp))?;
        if let Err(e) = std::fs::rename(&target, &b) {
            return Err(if is_locked(&e) {
                locked(with_cleanup(fail("target_locked"), &tmp))
            } else {
                with_cleanup(fail(format!("replace_failed kind={:?}", e.kind())), &tmp).into()
            });
        }
        backup = Some(b);
    }
    if let Err(e) = std::fs::rename(&tmp, &target) {
        let restored = backup
            .as_ref()
            .is_none_or(|b| std::fs::rename(b, &target).is_ok());
        let reason = if is_locked(&e) {
            "target_locked".to_string()
        } else {
            format!("replace_failed kind={:?}", e.kind())
        };
        let error = with_cleanup(
            fail(format!(
                "{reason} restored={}",
                if restored { "yes" } else { "no" }
            )),
            &tmp,
        );
        return Err(if is_locked(&e) {
            locked(error)
        } else {
            error.into()
        });
    }
    let replaced = backup.is_some();
    // install.ps1 removes the old exe; one still running stays as the backup.
    let kept_backup = backup.filter(|b| std::fs::remove_file(b).is_err());
    Ok(Placed {
        target,
        kept_backup,
        replaced,
        mark_kept,
    })
}

/// Remove the temporary copy; the detail says when that failed too.
fn with_cleanup(err: ClientError, tmp: &Path) -> ClientError {
    match std::fs::remove_file(tmp) {
        Ok(()) => err,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => err,
        Err(e) => ClientError::local(
            ErrorCode::CliSelfInstallFailed,
            format!(
                "{} cleanup=failed ({:?}) path={}",
                err.detail().unwrap_or_default(),
                e.kind(),
                tmp.display()
            ),
        ),
    }
}

// ── config.toml ────────────────────────────────────────────────────────

/// What [`write_config`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum ConfigWrite {
    /// The file already points at this server.
    Unchanged,
    Written {
        backup: Option<PathBuf>,
        /// The other server the file named before.
        previous_host: Option<String>,
    },
}

fn key_line(line: &str, key: &str) -> Option<String> {
    let rest = line.trim_start().strip_prefix(key)?;
    let value = rest.trim_start().strip_prefix('=')?;
    Some(value.trim().to_string())
}

/// install.ps1's `Write-GstnConfig`: `host` (and `allow_http = true`) go
/// first; every other line of an existing file is kept, the file itself is
/// backed up as `config.toml.bak-<stamp>`; written beside it, then renamed.
pub fn write_config(dir: &Path, base: &str, allow_http: bool, stamp: u64) -> Result<ConfigWrite> {
    let file = dir.join("config.toml");
    let unwritable = |e: &std::io::Error| {
        fail(format!(
            "config_unwritable kind={:?} path={}",
            e.kind(),
            file.display()
        ))
    };
    let old = match std::fs::read_to_string(&file) {
        Ok(t) => Some(t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(fail(format!(
                "config_unreadable kind={:?} path={}",
                e.kind(),
                file.display()
            )))
        }
    };
    let mut lines = vec![format!("host = \"{base}\"")];
    if allow_http {
        lines.push("allow_http = true".to_string());
    }
    let mut backup = None;
    let mut previous_host = None;
    let kept: Vec<String> = match &old {
        None => vec!["# gstn の設定（gstn.exe のインストールが書きました）。".to_string()],
        Some(old) => {
            let old_host = old.lines().find_map(|l| {
                key_line(l, "host").and_then(|v| {
                    v.strip_prefix('"')
                        .and_then(|v| v.split('"').next())
                        .map(|h| h.trim_end_matches('/').to_string())
                })
            });
            let has_allow = old
                .lines()
                .any(|l| key_line(l, "allow_http").as_deref() == Some("true"));
            if old_host.as_deref() == Some(base) && (has_allow || !allow_http) {
                return Ok(ConfigWrite::Unchanged);
            }
            let mut b = file.as_os_str().to_os_string();
            b.push(format!(".bak-{stamp}"));
            let b = PathBuf::from(b);
            std::fs::copy(&file, &b).map_err(|e| unwritable(&e))?;
            backup = Some(b);
            previous_host = old_host.filter(|h| h != base);
            let mut kept: Vec<String> = old
                .lines()
                .filter(|l| key_line(l, "host").is_none() && key_line(l, "allow_http").is_none())
                .map(str::to_string)
                .collect();
            while kept.last().is_some_and(String::is_empty) {
                kept.pop();
            }
            kept
        }
    };
    lines.extend(kept);
    let body = lines.join("\n") + "\n";
    std::fs::create_dir_all(dir).map_err(|e| unwritable(&e))?;
    let tmp = dir.join(format!(".config.toml.{}.tmp", std::process::id()));
    if let Err(e) = std::fs::write(&tmp, body) {
        return Err(with_cleanup(unwritable(&e), &tmp));
    }
    if let Err(e) = std::fs::rename(&tmp, &file) {
        return Err(with_cleanup(unwritable(&e), &tmp));
    }
    Ok(ConfigWrite::Written {
        backup,
        previous_host,
    })
}

// ── the platform steps ─────────────────────────────────────────────────

/// What the flow needs from the machine beyond files: replaced in tests.
pub trait Platform {
    /// Add `dir` to the user PATH; `true` when it was added.
    fn add_to_user_path(&mut self, dir: &Path) -> Result<bool>;
    /// `gstn setup` in-process, as the installed exe.
    fn run_setup(&mut self, installed_exe: &Path, io: &mut Io<'_>) -> Result<()>;
}

/// The real machine: `powershell.exe` for the PATH, `gstn setup` in-process.
pub struct SystemPlatform<'e> {
    pub env: EnvFn<'e>,
}

impl Platform for SystemPlatform<'_> {
    fn add_to_user_path(&mut self, dir: &Path) -> Result<bool> {
        run_add_path(&powershell_path(self.env)?, dir, POWERSHELL_TIMEOUT)
    }

    fn run_setup(&mut self, installed_exe: &Path, io: &mut Io<'_>) -> Result<()> {
        crate::app::setup_for_install(self.env, &installed_exe.to_string_lossy(), io)
    }
}

/// The system's own PowerShell under `%SystemRoot%`; never a bare
/// `powershell.exe` looked up through PATH or the current folder.
pub fn powershell_path(env: EnvFn<'_>) -> Result<PathBuf> {
    env("SystemRoot")
        .filter(|r| !r.trim().is_empty())
        .map(|r| {
            PathBuf::from(r)
                .join("System32")
                .join("WindowsPowerShell")
                .join("v1.0")
                .join("powershell.exe")
        })
        .ok_or_else(|| fail("powershell_not_runnable (SystemRoot is not set)"))
}

/// Run [`ADD_PATH_SCRIPT`] with `ps` (an argument vector, the folder in an
/// environment variable), at most `timeout`.
pub fn run_add_path(ps: &Path, dir: &Path, timeout: Duration) -> Result<bool> {
    let mut child = std::process::Command::new(ps)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            ADD_PATH_SCRIPT,
        ])
        .env("GSTN_INSTALL_DIR", dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| fail(format!("powershell_not_runnable kind={:?}", e.kind())))?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(st)) => {
                return match st.code() {
                    Some(0) => Ok(false),
                    Some(PS_ADDED) => Ok(true),
                    Some(c) => Err(fail(format!("path_update_failed exit={c}"))),
                    None => Err(fail("path_update_failed exit=signal")),
                }
            }
            Ok(None) if start.elapsed() > timeout => {
                let killed = child.kill().and_then(|()| child.wait());
                return Err(fail(format!(
                    "powershell_timeout (cleanup: {})",
                    if killed.is_ok() { "ok" } else { "failed" }
                )));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => {
                return Err(fail(format!("powershell_not_runnable kind={:?}", e.kind())));
            }
        }
    }
}

// ── the conversation ───────────────────────────────────────────────────

fn say(io: &mut Io<'_>, text: &str) -> Result<()> {
    write!(io.stdout, "{text}")
        .and_then(|()| io.stdout.flush())
        .map_err(|e| {
            ClientError::local(
                ErrorCode::CliOutputFailed,
                format!("stream=stdout kind={:?}", e.kind()),
            )
        })
}

/// One line of input (without the line end), `None` at the end of input.
pub fn read_line(io: &mut Io<'_>) -> Result<Option<String>> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match io.stdin.read(&mut byte) {
            Ok(0) if buf.is_empty() => return Ok(None),
            Ok(0) => break,
            Ok(_) if byte[0] == b'\n' => break,
            Ok(_) => {
                if buf.len() < MAX_LINE_BYTES {
                    buf.push(byte[0]);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(fail(format!("input_closed kind={:?}", e.kind()))),
        }
    }
    Ok(Some(
        String::from_utf8_lossy(&buf)
            .trim_end_matches('\r')
            .to_string(),
    ))
}

fn ask(io: &mut Io<'_>, prompt: &str) -> Result<String> {
    say(io, prompt)?;
    read_line(io)?.ok_or_else(|| fail("input_closed"))
}

fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(d)) => d == "localhost",
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

/// Everything the flow knows before it asks anything.
#[derive(Debug, Clone)]
pub struct Plan {
    /// The running exe.
    pub exe: PathBuf,
    /// `%LOCALAPPDATA%\Programs\gstn`.
    pub install_dir: PathBuf,
    /// gstn's config folder (`%APPDATA%\gstn` or `GSTN_CONFIG_DIR`).
    pub config_dir: PathBuf,
    /// The server named by the download's Mark-of-the-Web.
    pub zone_server: Option<Url>,
    /// The `host` of an existing config.toml.
    pub config_host: Option<String>,
    /// `GSTN_HOST`, when set (it wins over config.toml).
    pub env_host: Option<String>,
    /// `GSTN_TOKEN` is set.
    pub env_token: bool,
    /// For the config backup's name.
    pub stamp: u64,
}

/// How the flow ended when nothing failed.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    LoggedIn,
    LoginSkipped,
    LoginFailed,
}

fn yes(answer: &str) -> bool {
    matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

fn choose_server(plan: &Plan, io: &mut Io<'_>) -> Result<Url> {
    let zone = plan.zone_server.clone();
    let configured = plan
        .config_host
        .as_deref()
        .and_then(|h| parse_host(h, true).ok());
    let candidate: Option<(Url, &str)> = match (zone, configured) {
        // config.toml already names another server: it stays unless the
        // person explicitly switches (as `gstn setup --server` keeps it).
        (Some(z), Some(c)) if host_key(&z) != host_key(&c) => {
            let answer = ask(
                io,
                &format!(
                    "\n今の設定の接続先:         {}\nダウンロードしたサーバー: {}\n\
                     この PC の gstn は、いま別のサーバーにつながる設定です。ダウンロードしたサーバーに切り替えますか？\n\
                     切り替えるときは y を入力してください（Enter だけなら今の設定のままです）: ",
                    host_key(&c),
                    host_key(&z)
                ),
            )?;
            Some(if yes(&answer) {
                (z, "ダウンロードしたサーバー")
            } else {
                (c, "今の設定")
            })
        }
        (Some(z), _) => Some((z, "ダウンロードしたサーバー")),
        (None, Some(c)) => Some((c, "今の設定")),
        (None, None) => None,
    };
    for _ in 0..URL_ATTEMPTS {
        let typed = match &candidate {
            Some((url, from)) => {
                let answer = ask(
                    io,
                    &format!(
                        "\n接続先のサーバー（{from}）: {}\nよければ Enter、違うときは正しい URL を入力してください: ",
                        host_key(url)
                    ),
                )?;
                if answer.trim().is_empty() {
                    return Ok(url.clone());
                }
                answer
            }
            None => ask(
                io,
                "\nGitStation のサーバーの URL を入力してください（例: https://git.example.internal）: ",
            )?,
        };
        if let Ok(url) = parse_host(typed.trim(), true) {
            return Ok(url);
        }
        say(
            io,
            "URL の形が違います。https:// か http:// で始まるサーバーの URL を入力してください（例: https://git.example.internal）。\n",
        )?;
    }
    Err(fail("server_url_invalid"))
}

/// The whole install, as a conversation on `io`.
pub fn install(plan: &Plan, platform: &mut dyn Platform, io: &mut Io<'_>) -> Result<Outcome> {
    let target = plan.install_dir.join(EXE_NAME);
    say(
        io,
        &format!(
            "GitStation の CLI（gstn）をこの PC にインストールします。\n\
             \x20 1. gstn.exe を {} に置きます（前の版があれば置き換えます）\n\
             \x20 2. そのフォルダーを PATH に足します（新しく開いたターミナルで gstn と打てるようになります）\n\
             \x20 3. 接続先のサーバーを設定します\n\
             \x20 4. 続けて、この PC を GitStation に接続（ログイン）できます\n\
             管理者の権限は要りません。\n\n\
             Enter でインストールします（やめるときはウィンドウを閉じてください）",
            plan.install_dir.display()
        ),
    )?;
    read_line(io)?.ok_or_else(|| fail("input_closed"))?;

    let server = choose_server(plan, io)?;
    let base = host_key(&server);
    let allow_http = server.scheme() == "http" && !is_loopback(&server);
    if allow_http {
        // Never on a bare Enter: the person says yes to plain http.
        let answer = ask(
            io,
            &format!(
                "\n警告: {base} は暗号化されていない http:// のサーバーです。\
                 この PC のトークン（パスワードの代わり）と git の中身が、暗号化されずにネットワークを流れます。\
                 社内の試験用サーバーだけで使ってください（config.toml に allow_http = true を書きます）。\n\
                 この http:// のサーバーを使いますか？ 使うときは y を入力してください（Enter だけならやめます）: "
            ),
        )?;
        if !yes(&answer) {
            say(io, "http:// のサーバーは使わないことにしました。インストールをやめます（何も変えていません）。\n")?;
            return Err(fail("http_declined"));
        }
    }
    say(io, &format!("\n==> {base} に接続するよう設定します\n"))?;
    if let Some(h) = plan
        .env_host
        .as_deref()
        .filter(|h| h.trim_end_matches('/') != base)
    {
        say(io, &format!("警告: 環境変数 GSTN_HOST（{h}）が設定されています。gstn は config.toml より GSTN_HOST を優先します。\n"))?;
    }
    if plan.env_token {
        say(io, "警告: 環境変数 GSTN_TOKEN が設定されています。gstn は保存したトークンより GSTN_TOKEN を優先します。要らなければ消してください。\n")?;
    }

    say(io, "==> gstn.exe を置いています\n")?;
    if is_same_file(&plan.exe, &target) {
        say(
            io,
            &format!(
                "{} はインストール済みの gstn です。そのまま使います。\n",
                target.display()
            ),
        )?;
    } else {
        let placed = match place_exe(&plan.exe, &plan.install_dir) {
            Ok(p) => p,
            Err(f) => {
                match f.kind {
                    PlaceFailureKind::Locked => say(io, &format!("{} は使われているため置き換えられません。ほかの gstn のウィンドウ（Claude Code が動かしている gstn も）を閉じてから、もう一度実行してください。\n", target.display()))?,
                    PlaceFailureKind::Other => {}
                }
                return Err(f.error);
            }
        };
        if placed.replaced {
            say(
                io,
                &format!("{} を新しい版に置き換えました。\n", placed.target.display()),
            )?;
        } else {
            say(io, &format!("{} に置きました。\n", placed.target.display()))?;
        }
        if let Some(b) = &placed.kept_backup {
            say(
                io,
                &format!(
                    "前の版は使われていたため {} に残しました（あとで消してかまいません）。\n",
                    b.display()
                ),
            )?;
        }
        if placed.mark_kept {
            say(io, "注意: ダウンロードの印（Mark-of-the-Web）を外せませんでした。初めて実行するとき Windows が確認することがあります。\n")?;
        }
    }

    say(io, "==> PATH を確かめています\n")?;
    if platform.add_to_user_path(&plan.install_dir)? {
        say(
            io,
            &format!(
                "PATH に {} を足しました（新しく開いたターミナルから有効です）。\n",
                plan.install_dir.display()
            ),
        )?;
    } else {
        say(io, "PATH にはもう入っています。\n")?;
    }

    say(io, "==> 設定を書いています\n")?;
    let file = plan.config_dir.join("config.toml");
    match write_config(&plan.config_dir, &base, allow_http, plan.stamp)? {
        ConfigWrite::Unchanged => say(
            io,
            &format!(
                "設定 {} はこのサーバーを指しています。そのまま使います。\n",
                file.display()
            ),
        )?,
        ConfigWrite::Written {
            backup,
            previous_host,
        } => {
            if let (Some(old), Some(b)) = (&previous_host, &backup) {
                say(io, &format!("警告: 設定 {} は別のサーバー（{old}）を指していました。このサーバー（{base}）に書き換えます。元の設定は {} に残しました。\n", file.display(), b.display()))?;
            } else if let Some(b) = &backup {
                say(
                    io,
                    &format!(
                        "設定 {} を書き直しました。元の設定は {} に残しました。\n",
                        file.display(),
                        b.display()
                    ),
                )?;
            } else {
                say(io, &format!("設定 {} を書きました。\n", file.display()))?;
            }
        }
    }

    let answer = ask(io, "\n続けてログインしますか？ [Y/n] ")?;
    if !matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "" | "y" | "yes"
    ) {
        say(io, "\ngstn のインストールが終わりました。ログインはあとで、新しいターミナルで gstn setup を実行してください。\n")?;
        return Ok(Outcome::LoginSkipped);
    }
    say(
        io,
        "==> この PC を GitStation に接続しています（gstn setup: ブラウザーで承認してください）\n",
    )?;
    match platform.run_setup(&target, io) {
        Ok(()) => {
            say(io, "\ngstn のインストールとログインが終わりました。新しいターミナルで gstn --help を試してください。\n")?;
            Ok(Outcome::LoggedIn)
        }
        Err(e) => {
            say(io, &format!("\n{}\n", e.human()))?;
            say(io, "gstn のインストールは終わりました。ログインはまだです: 新しいターミナルで gstn setup を実行し、ブラウザーで承認してください（この PC でブラウザーを開けないときは gstn setup --device-code）。\n")?;
            Ok(Outcome::LoginFailed)
        }
    }
}

/// The [`Plan`] of this process.
pub fn plan_from_env(env: EnvFn<'_>, exe: &Path, io: &mut Io<'_>) -> Result<Plan> {
    if !cfg!(windows) {
        return Err(fail("not_windows"));
    }
    let install_dir = install_dir(env)?;
    let config_dir = config_dir(env, None)?;
    let zone_server = match read_capped(&zone_identifier_path(exe)) {
        ZoneText::Text(t) => server_from_zone_identifier(&t),
        ZoneText::Missing | ZoneText::TooLarge | ZoneText::Unreadable(_) => None,
    };
    let config_host = match file_host(&config_dir) {
        Ok(h) => h,
        Err(e) => {
            // A broken config.toml is rewritten (and backed up) below.
            say(
                io,
                &format!(
                    "注意: 今の設定ファイルを読めませんでした（{}）。インストールで書き直します。\n",
                    e.detail().unwrap_or_default()
                ),
            )?;
            None
        }
    };
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    Ok(Plan {
        exe: exe.to_path_buf(),
        install_dir,
        config_dir,
        zone_server,
        config_host,
        env_host: env("GSTN_HOST").filter(|h| !h.trim().is_empty()),
        env_token: env("GSTN_TOKEN").is_some_and(|t| !t.trim().is_empty()),
        stamp,
    })
}

/// The double-click: install, print the result, wait for Enter so the
/// console window stays open. Returns the exit code.
pub fn double_click(env: EnvFn<'_>, exe: &Path, io: &mut Io<'_>) -> i32 {
    let mut platform = SystemPlatform { env };
    let result = plan_from_env(env, exe, io).and_then(|p| install(&p, &mut platform, io));
    finish(result, io)
}

/// Print the result and wait for Enter.
pub fn finish(result: Result<Outcome>, io: &mut Io<'_>) -> i32 {
    let code = match &result {
        Ok(_) => 0,
        Err(e) => e.exit().code(),
    };
    let text = match &result {
        Ok(_) => String::new(),
        Err(e) => format!("\ngstn をインストールできませんでした。\n{}\n", e.human()),
    };
    // The console is all there is: if it cannot be written to or read
    // from, the exit code is what is left to tell.
    if say(io, &format!("{text}\nEnter キーで閉じます")).is_ok() {
        drop(read_line(io));
    }
    code
}

#[cfg(test)]
#[path = "self_install_tests.rs"]
mod tests;
