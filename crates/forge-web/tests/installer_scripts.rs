#![allow(clippy::expect_used, clippy::panic)] // tests may fail loudly (rust/testing.md)
//! The rendered installer scripts parse (ADR-0042): `install.ps1` with the
//! PowerShell parser (`[System.Management.Automation.Language.Parser]`,
//! Windows PowerShell 5.1 or pwsh, whichever is installed) and
//! `install.sh` with `sh -n` (and `dash -n` when present). A missing
//! interpreter is reported on stderr and that check is skipped; CI on
//! Linux always has `sh`.

use std::io::Read as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use forge_web::routes::installer::{render, Script};

const BASE: &str = "http://10.0.0.5:3306";
const TIMEOUT: Duration = Duration::from_secs(120);

/// Run `cmd` with a timeout; `None` when the program does not exist.
fn run(mut cmd: Command) -> Option<(bool, String)> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => panic!("spawn {cmd:?}: {e}"),
    };
    let started = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait().expect("wait") {
            break s;
        }
        if started.elapsed() > TIMEOUT {
            let _ = child.kill();
            panic!("{cmd:?} timed out after {TIMEOUT:?}");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    // Bytes, not a String: Windows PowerShell writes Japanese messages in the
    // console code page, which is not UTF-8 (a String read would come back
    // empty and hide the output).
    let mut out = Vec::new();
    if let Some(mut s) = child.stdout.take() {
        s.read_to_end(&mut out).expect("read stdout");
    }
    if let Some(mut s) = child.stderr.take() {
        s.read_to_end(&mut out).expect("read stderr");
    }
    Some((status.success(), String::from_utf8_lossy(&out).into_owned()))
}

fn write(dir: &Path, name: &str, body: &str) -> std::path::PathBuf {
    let p = dir.join(name);
    std::fs::write(&p, body).expect("write script");
    p
}

#[test]
fn the_rendered_ps1_parses_in_powershell() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = write(
        dir.path(),
        "install.ps1",
        &render(Script::Ps1, Some(BASE)).expect("render"),
    );
    // The file is read as UTF-8 explicitly (5.1 would read a BOM-less file
    // as the ANSI code page); the path comes in through the environment.
    let check = "$t = [System.IO.File]::ReadAllText($env:GSTN_PS1, [System.Text.Encoding]::UTF8); \
                 $tok = $null; $err = $null; \
                 [void][System.Management.Automation.Language.Parser]::ParseInput($t, [ref]$tok, [ref]$err); \
                 if ($err.Count -gt 0) { $err | ForEach-Object { \"$($_.Extent.StartLineNumber): $($_.Message)\" }; exit 1 }; \
                 'parsed'";
    let mut ran = false;
    for exe in ["powershell", "pwsh"] {
        let mut cmd = Command::new(exe);
        cmd.args(["-NoProfile", "-NonInteractive", "-Command", check])
            .env("GSTN_PS1", &path);
        match run(cmd) {
            None => continue,
            Some((ok, out)) => {
                assert!(ok, "{exe} could not parse install.ps1:\n{out}");
                assert!(out.contains("parsed"), "{exe}: {out}");
                ran = true;
            }
        }
    }
    if !ran {
        eprintln!("skipped: neither powershell nor pwsh is installed");
    }
}

#[test]
fn the_rendered_sh_passes_sh_n() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = write(
        dir.path(),
        "install.sh",
        &render(Script::Sh, Some(BASE)).expect("render"),
    );
    let mut ran = false;
    for exe in ["sh", "dash"] {
        let mut cmd = Command::new(exe);
        cmd.arg("-n").arg(&path);
        match run(cmd) {
            None => continue,
            Some((ok, out)) => {
                assert!(ok, "{exe} -n install.sh failed:\n{out}");
                ran = true;
            }
        }
    }
    if !ran {
        eprintln!("skipped: neither sh nor dash is installed");
    }
}

const OLD_CONFIG: &str = "host = \"https://old.example.internal\"\nca_file = \"/etc/ssl/internal-ca.pem\"\ntimeout_secs = 60\n\n[update]\nchannel = \"stable\"\n";

/// The config written over one that pointed at another server keeps the
/// other settings, puts `host` before any table, and leaves a backup.
fn assert_rewritten(dir: &Path, base: &str, allow_http: bool) {
    let cfg = std::fs::read_to_string(dir.join("config.toml")).expect("config written");
    assert!(
        cfg.starts_with(&format!("host = \"{base}\"\n")),
        "host first:\n{cfg}"
    );
    assert!(!cfg.contains("old.example.internal"), "{cfg}");
    assert!(
        cfg.contains("ca_file = \"/etc/ssl/internal-ca.pem\""),
        "{cfg}"
    );
    assert!(cfg.contains("timeout_secs = 60"), "{cfg}");
    assert!(cfg.contains("[update]\nchannel = \"stable\""), "{cfg}");
    assert_eq!(cfg.contains("allow_http = true"), allow_http, "{cfg}");
    let backups: Vec<_> = std::fs::read_dir(dir)
        .expect("dir")
        .filter_map(Result::ok)
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("config.toml.bak-")
        })
        .collect();
    assert_eq!(backups.len(), 1, "one backup");
    assert_eq!(
        std::fs::read_to_string(backups[0].path()).expect("backup"),
        OLD_CONFIG
    );
    let leftovers = std::fs::read_dir(dir)
        .expect("dir")
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
        .count();
    assert_eq!(leftovers, 0, "no temporary file left");
}

#[test]
fn the_ps1_config_step_keeps_other_settings_and_backs_up_another_host() {
    let dir = tempfile::tempdir().expect("tempdir");
    let script = write(
        dir.path(),
        "install.ps1",
        &render(Script::Ps1, Some(BASE)).expect("render"),
    );
    let cfg_dir = dir.path().join("cfg");
    std::fs::create_dir(&cfg_dir).expect("cfg dir");
    std::fs::write(cfg_dir.join("config.toml"), OLD_CONFIG).expect("old config");
    // Only the two functions are taken from the script (by its own parser)
    // and run; the installer itself (network, PATH, sign-in) never runs.
    let check = "$t = [System.IO.File]::ReadAllText($env:GSTN_PS1, [System.Text.Encoding]::UTF8); \
                 $ast = [System.Management.Automation.Language.Parser]::ParseInput($t, [ref]$null, [ref]$null); \
                 $fns = $ast.FindAll({ param($n) $n -is [System.Management.Automation.Language.FunctionDefinitionAst] -and ($n.Name -eq 'Write-GstnConfig' -or $n.Name -eq 'Write-GstnWarn') }, $true); \
                 foreach ($f in $fns) { . ([scriptblock]::Create($f.Extent.Text)) }; \
                 $GstnBase = $env:GSTN_BASE; \
                 Write-GstnConfig $env:GSTN_DIR $true; \
                 'configured'";
    let mut ran = false;
    for exe in ["powershell", "pwsh"] {
        let mut cmd = Command::new(exe);
        cmd.args(["-NoProfile", "-NonInteractive", "-Command", check])
            .env("GSTN_PS1", &script)
            .env("GSTN_DIR", &cfg_dir)
            .env("GSTN_BASE", BASE);
        if let Some((ok, out)) = run(cmd) {
            assert!(ok && out.contains("configured"), "{exe}:\n{out}");
            assert_rewritten(&cfg_dir, BASE, true);
            ran = true;
            break;
        }
    }
    if !ran {
        eprintln!("skipped: neither powershell nor pwsh is installed");
    }
}

#[test]
fn the_sh_config_step_keeps_other_settings_and_backs_up_another_host() {
    let dir = tempfile::tempdir().expect("tempdir");
    let rendered = render(Script::Sh, Some(BASE)).expect("render");
    // The functions without the final `main "$@"`: nothing else runs.
    let lib = rendered
        .strip_suffix("main \"$@\"\n")
        .expect("the script ends by calling main");
    write(dir.path(), "install-lib.sh", lib);
    std::fs::create_dir(dir.path().join("cfg")).expect("cfg dir");
    std::fs::write(dir.path().join("cfg").join("config.toml"), OLD_CONFIG).expect("old config");
    let mut ran = false;
    for exe in ["sh", "dash"] {
        let mut cmd = Command::new(exe);
        cmd.args(["-c", ". ./install-lib.sh; write_config cfg yes"])
            .current_dir(dir.path());
        if let Some((ok, out)) = run(cmd) {
            assert!(ok, "{exe}:\n{out}");
            assert_rewritten(&dir.path().join("cfg"), BASE, true);
            ran = true;
            break;
        }
    }
    if !ran {
        eprintln!("skipped: neither sh nor dash is installed");
    }
}
