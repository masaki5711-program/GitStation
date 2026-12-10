//! The `gstn` binary: wires the process's real stdin/stdout/stderr and
//! environment into `forge_client::app::run`.

use forge_client::app::{run, Io};
use forge_client::self_install;
use std::io::IsTerminal;

fn main() {
    // A crash must not leave a core dump holding a token (Unix).
    #[cfg(unix)]
    if let Err(e) = rustix::process::setrlimit(
        rustix::process::Resource::Core,
        rustix::process::Rlimit {
            current: Some(0),
            maximum: Some(0),
        },
    ) {
        eprintln!("warning: could not disable core dumps ({e})");
    }
    let args: Vec<String> = std::env::args().collect();
    let exe = std::env::current_exe()
        .ok()
        .and_then(|p| p.to_str().map(str::to_string))
        .unwrap_or_else(|| "gstn".to_string());
    let env = |k: &str| std::env::var(k).ok();
    let stdin_tty = std::io::stdin().is_terminal();
    let stdout_tty = std::io::stdout().is_terminal();
    let mut stdin = std::io::stdin().lock();
    let mut stdout = std::io::stdout().lock();
    let mut stderr = std::io::stderr().lock();
    let mut io = Io {
        stdin: &mut stdin,
        stdout: &mut stdout,
        stderr: &mut stderr,
        stdin_tty,
        stdout_tty,
    };
    // The downloaded gstn.exe, double-clicked: install it (Windows only;
    // the installed copy keeps printing the help).
    let double_clicked = match (std::env::current_exe(), self_install::install_dir(&env)) {
        (Ok(me), Ok(dir)) => self_install::should_self_install(
            &args,
            cfg!(windows),
            stdin_tty && stdout_tty,
            &me,
            &dir.join("gstn.exe"),
        )
        .then_some(me),
        (Err(_), _) | (_, Err(_)) => None,
    };
    let code = match double_clicked {
        Some(me) => self_install::double_click(&env, &me, &mut io),
        None => run(&args, &env, &exe, &mut io),
    };
    std::process::exit(code);
}
