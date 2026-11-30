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
    let mut out = String::new();
    if let Some(mut s) = child.stdout.take() {
        let _ = s.read_to_string(&mut out);
    }
    if let Some(mut s) = child.stderr.take() {
        let _ = s.read_to_string(&mut out);
    }
    Some((status.success(), out))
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
