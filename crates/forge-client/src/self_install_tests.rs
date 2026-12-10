//! Tests of the double-click install (synthetic paths and temp dirs only).

use super::*;
use crate::config::{Config, Overrides};
use std::cell::RefCell;

const GOOD: &str = "[ZoneTransfer]\r\nZoneId=3\r\nReferrerUrl=https://git.example.internal/-/cli\r\nHostUrl=https://git.example.internal/api/v1/clients/gstn/windows-x86_64/binary\r\n";

fn args(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| (*s).to_string()).collect()
}

fn tmp() -> tempfile::TempDir {
    tempfile::tempdir().expect("tempdir")
}

// ── Zone.Identifier ────────────────────────────────────────────────────

#[test]
fn the_server_comes_from_the_download_url() {
    let u = server_from_zone_identifier(GOOD).expect("server");
    assert_eq!(host_key(&u), "https://git.example.internal");
    let http = "[ZoneTransfer]\nZoneId=3\nHostUrl=http://10.0.0.5:3306/api/v1/clients/gstn/windows-x86_64/binary\n";
    let u = server_from_zone_identifier(http).expect("http server");
    assert_eq!(host_key(&u), "http://10.0.0.5:3306");
    // A UTF-8 BOM in front is fine.
    let bom = format!("\u{feff}{GOOD}");
    assert!(server_from_zone_identifier(&bom).is_some());
}

#[test]
fn only_the_gstn_download_path_names_a_server() {
    let with = |url: &str| format!("[ZoneTransfer]\nZoneId=3\nHostUrl={url}\n");
    for bad in [
        "https://git.example.internal/api/v1/clients/gstn/linux-x86_64/binary",
        "https://git.example.internal/evil/api/v1/clients/gstn/windows-x86_64/binary",
        "https://git.example.internal/",
        "https://git.example.internal/api/v1/clients/gstn/windows-x86_64/binary?x=1",
        "https://git.example.internal/api/v1/clients/gstn/windows-x86_64/binary#f",
        "https://user:pw@git.example.internal/api/v1/clients/gstn/windows-x86_64/binary",
        "javascript:alert(1)//api/v1/clients/gstn/windows-x86_64/binary",
        "file:///C:/api/v1/clients/gstn/windows-x86_64/binary",
        "ftp://git.example.internal/api/v1/clients/gstn/windows-x86_64/binary",
        "about:internet",
        "not a url",
    ] {
        assert_eq!(server_from_zone_identifier(&with(bad)), None, "{bad}");
    }
    assert_eq!(
        server_from_zone_identifier("[ZoneTransfer]\nZoneId=3\n"),
        None
    );
    assert_eq!(server_from_zone_identifier(""), None);
}

#[test]
fn the_zone_stream_is_read_capped() {
    let d = tmp();
    assert_eq!(read_capped(&d.path().join("missing")), ZoneText::Missing);
    let small = d.path().join("small");
    std::fs::write(&small, GOOD).expect("write");
    assert_eq!(read_capped(&small), ZoneText::Text(GOOD.to_string()));
    let big = d.path().join("big");
    std::fs::write(&big, "x".repeat(MAX_ZONE_BYTES as usize + 1)).expect("write");
    assert_eq!(read_capped(&big), ZoneText::TooLarge);
    let exact = d.path().join("exact");
    std::fs::write(&exact, "x".repeat(MAX_ZONE_BYTES as usize)).expect("write");
    assert!(matches!(read_capped(&exact), ZoneText::Text(_)));
    let binary = d.path().join("binary");
    std::fs::write(&binary, [0xff, 0xfe, 0x00]).expect("write");
    assert_eq!(
        read_capped(&binary),
        ZoneText::Unreadable(std::io::ErrorKind::InvalidData)
    );
    assert!(zone_identifier_path(Path::new("C:/x/gstn.exe"))
        .to_string_lossy()
        .ends_with("gstn.exe:Zone.Identifier"));
}

// ── the decision ───────────────────────────────────────────────────────

#[test]
fn only_a_bare_double_click_of_another_copy_installs() {
    let d = tmp();
    let downloaded = d.path().join("Downloads").join("gstn.exe");
    let installed = d.path().join("Programs").join("gstn").join("gstn.exe");
    for f in [&downloaded, &installed] {
        std::fs::create_dir_all(f.parent().expect("parent")).expect("dir");
        std::fs::write(f, b"exe").expect("write");
    }
    let bare = args(&["gstn"]);
    assert!(should_self_install(
        &bare,
        true,
        true,
        &downloaded,
        &installed
    ));
    // Not installed yet: still a double-click.
    let nowhere = d.path().join("none").join("gstn.exe");
    assert!(should_self_install(
        &bare,
        true,
        true,
        &downloaded,
        &nowhere
    ));
    // The installed copy prints the help as before.
    assert!(!should_self_install(
        &bare, true, true, &installed, &installed
    ));
    // Any argument, another platform, or no console: never.
    assert!(!should_self_install(
        &args(&["gstn", "--help"]),
        true,
        true,
        &downloaded,
        &installed
    ));
    assert!(!should_self_install(
        &bare,
        false,
        true,
        &downloaded,
        &installed
    ));
    assert!(!should_self_install(
        &bare,
        true,
        false,
        &downloaded,
        &installed
    ));
}

#[test]
fn the_install_folder_is_under_localappdata() {
    let env = |k: &str| (k == "LOCALAPPDATA").then(|| "C:/Users/u/AppData/Local".to_string());
    let dir = install_dir(&env).expect("dir");
    assert!(dir.ends_with(Path::new("Programs").join("gstn")));
    let none = |_: &str| None;
    let e = install_dir(&none).expect_err("missing");
    assert_eq!(e.code_id(), "FG-CLI-0020");
    assert_eq!(e.detail(), Some("reason=no_localappdata"));
}

// ── placing the exe ────────────────────────────────────────────────────

#[test]
fn backups_take_the_first_free_number() {
    let d = tmp();
    let target = d.path().join("gstn.exe");
    assert!(backup_path(&target, 3)
        .to_string_lossy()
        .ends_with("gstn.exe.old-3"));
    assert_eq!(next_backup(&target).expect("b"), backup_path(&target, 1));
    std::fs::write(backup_path(&target, 1), b"old").expect("write");
    std::fs::write(backup_path(&target, 2), b"old").expect("write");
    assert_eq!(next_backup(&target).expect("b"), backup_path(&target, 3));
}

#[test]
fn the_exe_is_placed_then_replaced() {
    let d = tmp();
    let src = d.path().join("gstn-download.exe");
    std::fs::write(&src, b"v1").expect("write");
    let dir = d.path().join("Programs").join("gstn");
    let first = place_exe(&src, &dir).expect("place");
    assert_eq!(first.target, dir.join("gstn.exe"));
    assert!(!first.replaced);
    assert_eq!(first.kept_backup, None);
    assert_eq!(std::fs::read(&first.target).expect("read"), b"v1");
    std::fs::write(&src, b"v2").expect("write");
    let second = place_exe(&src, &dir).expect("replace");
    assert!(second.replaced);
    assert_eq!(second.kept_backup, None, "an unused old exe is removed");
    assert_eq!(std::fs::read(&second.target).expect("read"), b"v2");
    let left: Vec<_> = std::fs::read_dir(&dir)
        .expect("dir")
        .map(|e| e.expect("entry").file_name())
        .collect();
    assert_eq!(left, vec![std::ffi::OsString::from("gstn.exe")]);
}

#[test]
fn a_missing_source_is_a_copy_failure() {
    let d = tmp();
    let f = place_exe(&d.path().join("nope.exe"), &d.path().join("p")).expect_err("fails");
    assert_eq!(f.kind, PlaceFailureKind::Other);
    let e = f.error;
    assert_eq!(e.code_id(), "FG-CLI-0020");
    assert!(e
        .detail()
        .expect("detail")
        .starts_with("reason=copy_failed"));
}

#[test]
fn self_install_refuses_a_locked_target() {
    let d = tmp();
    let src = d.path().join("new.exe");
    std::fs::write(&src, b"v2").expect("write");
    let dir = d.path().join("p");
    std::fs::create_dir_all(&dir).expect("dir");
    let target = dir.join("gstn.exe");
    std::fs::write(&target, b"v1").expect("write");
    let Some(held) = hold_exclusively(&target) else {
        // No mandatory file locks on this platform: nothing to refuse.
        return;
    };
    let f = place_exe(&src, &dir).expect_err("locked");
    assert_eq!(f.kind, PlaceFailureKind::Locked, "a typed reason");
    let e = f.error;
    assert_eq!(e.code_id(), "FG-CLI-0020");
    assert!(
        e.detail().expect("detail").contains("target_locked"),
        "{:?}",
        e.detail()
    );
    // Nothing half-done: the old exe is where it was, no temp file is left.
    drop(held);
    assert_eq!(std::fs::read(&target).expect("read"), b"v1");
    assert_eq!(std::fs::read_dir(&dir).expect("dir").count(), 1);
}

#[cfg(windows)]
fn hold_exclusively(p: &Path) -> Option<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    Some(
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(p)
            .expect("open exclusively"),
    )
}

#[cfg(not(windows))]
fn hold_exclusively(_: &Path) -> Option<std::fs::File> {
    None
}

// ── config.toml ────────────────────────────────────────────────────────

fn load(dir: &Path) -> Config {
    let none = |_: &str| None;
    Config::load(
        &none,
        &Overrides {
            host: None,
            config_dir: Some(dir.to_path_buf()),
        },
    )
    .expect("config loads")
}

#[test]
fn a_new_config_names_the_server() {
    let d = tmp();
    let dir = d.path().join("gstn");
    let w = write_config(&dir, "https://git.example.internal", false, 1).expect("write");
    assert_eq!(
        w,
        ConfigWrite::Written {
            backup: None,
            previous_host: None
        }
    );
    let text = std::fs::read_to_string(dir.join("config.toml")).expect("read");
    assert!(text.starts_with("host = \"https://git.example.internal\"\n"));
    assert!(!text.contains("allow_http"));
    assert_eq!(load(&dir).host_key(), "https://git.example.internal");
}

#[test]
fn a_plain_http_server_gets_allow_http() {
    let d = tmp();
    write_config(d.path(), "http://10.0.0.5:3306", true, 1).expect("write");
    let text = std::fs::read_to_string(d.path().join("config.toml")).expect("read");
    assert!(text.contains("allow_http = true\n"));
    assert_eq!(load(d.path()).host_key(), "http://10.0.0.5:3306");
    // Same server again: left alone.
    assert_eq!(
        write_config(d.path(), "http://10.0.0.5:3306", true, 2).expect("again"),
        ConfigWrite::Unchanged
    );
}

#[test]
fn another_server_is_replaced_with_a_backup_keeping_other_settings() {
    let d = tmp();
    let file = d.path().join("config.toml");
    std::fs::write(
        &file,
        "host = \"https://old.example.internal/\"\ntimeout_secs = 60\n\n[update]\nchannel = \"stable\"\n\n",
    )
    .expect("write");
    let w = write_config(d.path(), "https://git.example.internal", false, 42).expect("write");
    let backup = d.path().join("config.toml.bak-42");
    assert_eq!(
        w,
        ConfigWrite::Written {
            backup: Some(backup.clone()),
            previous_host: Some("https://old.example.internal".to_string())
        }
    );
    assert!(std::fs::read_to_string(&backup)
        .expect("backup")
        .contains("old.example.internal"));
    let text = std::fs::read_to_string(&file).expect("read");
    assert!(text.starts_with("host = \"https://git.example.internal\"\ntimeout_secs = 60\n"));
    assert!(text.contains("[update]"));
    assert!(!text.contains("old.example"));
    let cfg = load(d.path());
    assert_eq!(cfg.host_key(), "https://git.example.internal");
    assert_eq!(cfg.timeout, Duration::from_secs(60));
}

#[test]
fn the_same_server_without_http_is_unchanged() {
    let d = tmp();
    std::fs::write(
        d.path().join("config.toml"),
        "host = \"https://git.example.internal\"\n",
    )
    .expect("write");
    assert_eq!(
        write_config(d.path(), "https://git.example.internal", false, 1).expect("w"),
        ConfigWrite::Unchanged
    );
}

#[test]
fn the_path_script_takes_the_folder_from_the_environment() {
    assert!(ADD_PATH_SCRIPT.contains("$env:GSTN_INSTALL_DIR"));
    assert!(ADD_PATH_SCRIPT.contains("DoNotExpandEnvironmentNames"));
    assert!(ADD_PATH_SCRIPT.contains("exit 10"));
}

#[test]
fn a_missing_powershell_is_reported() {
    let d = tmp();
    let e = run_add_path(
        &d.path().join("no-such-powershell.exe"),
        d.path(),
        Duration::from_secs(1),
    )
    .expect_err("not runnable");
    assert!(e
        .detail()
        .expect("detail")
        .starts_with("reason=powershell_not_runnable"));
}

// ── the conversation ───────────────────────────────────────────────────

#[derive(Default)]
struct Fake {
    path_calls: RefCell<Vec<PathBuf>>,
    setup_calls: RefCell<Vec<PathBuf>>,
    setup_fails: bool,
}

impl Platform for Fake {
    fn add_to_user_path(&mut self, dir: &Path) -> Result<bool> {
        self.path_calls.borrow_mut().push(dir.to_path_buf());
        Ok(true)
    }
    fn run_setup(&mut self, installed_exe: &Path, _io: &mut Io<'_>) -> Result<()> {
        self.setup_calls
            .borrow_mut()
            .push(installed_exe.to_path_buf());
        if self.setup_fails {
            Err(ClientError::local(ErrorCode::CliSetupFailed, "reason=test"))
        } else {
            Ok(())
        }
    }
}

struct Run {
    out: String,
    result: Result<Outcome>,
}

fn plan(d: &Path, zone: Option<&str>, config_host: Option<&str>) -> Plan {
    let exe = d.join("Downloads").join("gstn.exe");
    std::fs::create_dir_all(exe.parent().expect("parent")).expect("dir");
    std::fs::write(&exe, b"exe").expect("write");
    Plan {
        exe,
        install_dir: d.join("Programs").join("gstn"),
        config_dir: d.join("config"),
        zone_server: zone.and_then(server_from_zone_identifier),
        config_host: config_host.map(str::to_string),
        env_host: None,
        env_token: false,
        stamp: 7,
    }
}

fn drive(plan: &Plan, fake: &mut Fake, input: &str) -> Run {
    let mut stdin = input.as_bytes();
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut io = Io {
        stdin: &mut stdin,
        stdout: &mut stdout,
        stderr: &mut stderr,
        stdin_tty: true,
        stdout_tty: true,
    };
    let result = install(plan, fake, &mut io);
    Run {
        out: String::from_utf8(stdout).expect("utf8"),
        result,
    }
}

#[test]
fn a_double_click_installs_with_the_download_server() {
    let d = tmp();
    let p = plan(d.path(), Some(GOOD), None);
    let mut fake = Fake::default();
    // Enter to start, Enter to accept the server, n for no login now.
    let r = drive(&p, &mut fake, "\r\n\r\nn\r\n");
    assert_eq!(r.result.expect("ok"), Outcome::LoginSkipped);
    assert!(r
        .out
        .contains("Enter でインストールします（やめるときはウィンドウを閉じてください）"));
    assert!(r
        .out
        .contains("接続先のサーバー（ダウンロードしたサーバー）: https://git.example.internal"));
    assert!(r.out.contains("続けてログインしますか？ [Y/n]"));
    assert!(r.out.contains("gstn setup"));
    assert_eq!(
        std::fs::read(p.install_dir.join("gstn.exe")).expect("installed"),
        b"exe"
    );
    assert_eq!(*fake.path_calls.borrow(), vec![p.install_dir.clone()]);
    assert!(fake.setup_calls.borrow().is_empty());
    assert_eq!(
        load(&p.config_dir).host_key(),
        "https://git.example.internal"
    );
}

#[test]
fn without_a_hint_the_url_is_typed_and_login_follows() {
    let d = tmp();
    let p = plan(d.path(), None, None);
    let mut fake = Fake::default();
    // ... then y to the plain-http warning, then Enter (= yes) to log in.
    let r = drive(&p, &mut fake, "\nnot a url\nhttp://10.0.0.5:3306\ny\n\n");
    assert_eq!(r.result.expect("ok"), Outcome::LoggedIn);
    assert!(r.out.contains("URL の形が違います"));
    assert!(r.out.contains("allow_http = true"));
    assert_eq!(
        *fake.setup_calls.borrow(),
        vec![p.install_dir.join("gstn.exe")],
        "setup runs as the installed exe"
    );
    let text = std::fs::read_to_string(p.config_dir.join("config.toml")).expect("cfg");
    assert!(text.contains("host = \"http://10.0.0.5:3306\"\nallow_http = true\n"));
}

#[test]
fn the_configured_server_can_be_corrected() {
    let d = tmp();
    let p = plan(d.path(), None, Some("https://old.example.internal"));
    let mut fake = Fake::default();
    let r = drive(&p, &mut fake, "\nhttps://git.example.internal\nn\n");
    assert!(r.result.is_ok());
    assert!(r.out.contains("（今の設定）: https://old.example.internal"));
    assert_eq!(
        load(&p.config_dir).host_key(),
        "https://git.example.internal"
    );
}

#[test]
fn a_failed_login_still_leaves_gstn_installed() {
    let d = tmp();
    let p = plan(d.path(), Some(GOOD), None);
    let mut fake = Fake {
        setup_fails: true,
        ..Fake::default()
    };
    let r = drive(&p, &mut fake, "\n\ny\n");
    assert_eq!(r.result.expect("ok"), Outcome::LoginFailed);
    assert!(r.out.contains("[FG-CLI-"));
    assert!(r.out.contains("ログインはまだです"));
    assert!(p.install_dir.join("gstn.exe").exists());
}

#[test]
fn closed_input_and_bad_urls_stop_with_the_code() {
    let d = tmp();
    let p = plan(d.path(), None, None);
    let e = drive(&p, &mut Fake::default(), "")
        .result
        .expect_err("closed");
    assert_eq!(e.detail(), Some("reason=input_closed"));
    let e = drive(&p, &mut Fake::default(), "\nx\ny\nz\n")
        .result
        .expect_err("bad urls");
    assert_eq!(e.code_id(), "FG-CLI-0020");
    assert_eq!(e.detail(), Some("reason=server_url_invalid"));
    assert!(
        !p.install_dir.join("gstn.exe").exists(),
        "nothing installed"
    );
}

#[test]
fn the_window_waits_for_enter_and_shows_the_message() {
    let mut stdin: &[u8] = b"\n";
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut io = Io {
        stdin: &mut stdin,
        stdout: &mut stdout,
        stderr: &mut stderr,
        stdin_tty: true,
        stdout_tty: true,
    };
    let code = finish(Err(fail("target_locked")), &mut io);
    assert_eq!(code, 1);
    let out = String::from_utf8(stdout).expect("utf8");
    assert!(out.contains("gstn をインストールできませんでした"));
    assert!(out.contains("[FG-CLI-0020]"));
    assert!(out.trim_end().ends_with("Enter キーで閉じます"));
    assert!(stdin.is_empty(), "the Enter was read");
}

#[test]
fn install_is_refused_off_windows() {
    if cfg!(windows) {
        return;
    }
    let none = |_: &str| None;
    let mut stdin: &[u8] = b"";
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut io = Io {
        stdin: &mut stdin,
        stdout: &mut stdout,
        stderr: &mut stderr,
        stdin_tty: true,
        stdout_tty: true,
    };
    let e = plan_from_env(&none, Path::new("/tmp/gstn"), &mut io).expect_err("refused");
    assert_eq!(e.detail(), Some("reason=not_windows"));
}

/// NTFS only: the real alternate data stream is read, and the installed
/// copy carries no Mark-of-the-Web.
#[cfg(windows)]
#[test]
fn the_mark_of_the_web_is_read_and_not_copied() {
    let d = tmp();
    let exe = d.path().join("gstn.exe");
    std::fs::write(&exe, b"exe").expect("write");
    if std::fs::write(zone_identifier_path(&exe), GOOD).is_err() {
        // Not NTFS (no alternate data streams): nothing to check.
        return;
    }
    let ZoneText::Text(t) = read_capped(&zone_identifier_path(&exe)) else {
        unreachable!("the stream was just written");
    };
    assert!(server_from_zone_identifier(&t).is_some());
    let placed = place_exe(&exe, &d.path().join("p")).expect("place");
    assert!(!placed.mark_kept);
    assert_eq!(
        read_capped(&zone_identifier_path(&placed.target)),
        ZoneText::Missing
    );
}

#[test]
fn a_plain_http_server_is_never_taken_on_a_bare_enter() {
    let d = tmp();
    let zone =
        "[ZoneTransfer]\nHostUrl=http://10.0.0.5:3306/api/v1/clients/gstn/windows-x86_64/binary\n";
    let p = plan(d.path(), Some(zone), None);
    let mut fake = Fake::default();
    // Enter to start, Enter to accept the server, Enter to the warning.
    let r = drive(&p, &mut fake, "\n\n\n");
    let e = r.result.expect_err("declined");
    assert_eq!(e.detail(), Some("reason=http_declined"));
    assert!(r.out.contains("暗号化されていない http://"));
    assert!(r.out.contains("使うときは y を入力してください"));
    assert!(!p.install_dir.join("gstn.exe").exists(), "nothing changed");
    assert!(!p.config_dir.join("config.toml").exists());
    assert!(fake.path_calls.borrow().is_empty());
    // An explicit y goes on.
    let r = drive(&p, &mut fake, "\n\ny\nn\n");
    assert_eq!(r.result.expect("ok"), Outcome::LoginSkipped);
    let text = std::fs::read_to_string(p.config_dir.join("config.toml")).expect("cfg");
    assert!(text.contains("allow_http = true"));
}

#[test]
fn a_loopback_http_server_needs_no_warning() {
    let d = tmp();
    let zone =
        "[ZoneTransfer]\nHostUrl=http://localhost:8080/api/v1/clients/gstn/windows-x86_64/binary\n";
    let p = plan(d.path(), Some(zone), None);
    let r = drive(&p, &mut Fake::default(), "\n\nn\n");
    assert_eq!(r.result.expect("ok"), Outcome::LoginSkipped);
    assert!(!r.out.contains("暗号化されていない"));
}

#[test]
fn a_configured_other_server_stays_unless_switching_is_chosen() {
    let d = tmp();
    let p = plan(d.path(), Some(GOOD), Some("https://old.example.internal"));
    // Enter to start, Enter to the switch question (keep), Enter to confirm, n.
    let r = drive(&p, &mut Fake::default(), "\n\n\nn\n");
    assert_eq!(r.result.expect("ok"), Outcome::LoginSkipped);
    assert!(r.out.contains("今の設定の接続先:"));
    assert!(r.out.contains("https://old.example.internal"));
    assert!(r.out.contains("https://git.example.internal"));
    assert!(r.out.contains("切り替えるときは y を入力してください"));
    assert_eq!(
        load(&p.config_dir).host_key(),
        "https://old.example.internal"
    );

    let d = tmp();
    let p = plan(d.path(), Some(GOOD), Some("https://old.example.internal"));
    let r = drive(&p, &mut Fake::default(), "\ny\n\nn\n");
    assert_eq!(r.result.expect("ok"), Outcome::LoginSkipped);
    assert_eq!(
        load(&p.config_dir).host_key(),
        "https://git.example.internal"
    );
}

#[test]
fn the_same_configured_server_is_not_asked_about() {
    let d = tmp();
    let p = plan(d.path(), Some(GOOD), Some("https://git.example.internal"));
    let r = drive(&p, &mut Fake::default(), "\n\nn\n");
    assert_eq!(r.result.expect("ok"), Outcome::LoginSkipped);
    assert!(!r.out.contains("切り替えますか"));
}

#[test]
fn powershell_comes_only_from_systemroot() {
    let none = |_: &str| None;
    let e = powershell_path(&none).expect_err("no SystemRoot");
    assert!(e
        .detail()
        .expect("detail")
        .starts_with("reason=powershell_not_runnable"));
    let env = |k: &str| (k == "SystemRoot").then(|| "C:/Windows".to_string());
    let p = powershell_path(&env).expect("path");
    assert!(p.is_absolute() || cfg!(not(windows)));
    assert!(p.ends_with(
        Path::new("System32")
            .join("WindowsPowerShell")
            .join("v1.0")
            .join("powershell.exe")
    ));
}

#[test]
fn config_failures_carry_the_io_kind() {
    let d = tmp();
    // The config "folder" is a file: nothing can be written under it.
    let not_a_dir = d.path().join("file");
    std::fs::write(&not_a_dir, b"x").expect("write");
    let e =
        write_config(&not_a_dir, "https://git.example.internal", false, 1).expect_err("unwritable");
    let detail = e.detail().expect("detail");
    assert!(
        detail.starts_with("reason=config_unreadable kind=")
            || detail.starts_with("reason=config_unwritable kind="),
        "{detail}"
    );
    // config.toml is a folder: unreadable, with the kind.
    let dir = d.path().join("cfg");
    std::fs::create_dir_all(dir.join("config.toml")).expect("dir");
    let e = write_config(&dir, "https://git.example.internal", false, 1).expect_err("unreadable");
    assert!(e
        .detail()
        .expect("detail")
        .starts_with("reason=config_unreadable kind="));
    // No temporary file is left behind.
    assert!(std::fs::read_dir(&dir).expect("dir").all(|e| !e
        .expect("entry")
        .file_name()
        .to_string_lossy()
        .ends_with(".tmp")));
}
