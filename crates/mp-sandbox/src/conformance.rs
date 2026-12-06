// SPDX-License-Identifier: GPL-3.0-or-later
//! Proving that the active isolation layers hold, from inside a sandbox.
//!
//! Each check runs a small shell script confined exactly like a worker and
//! inspects what it can see and do:
//!
//! * it runs as the worker uid and gid, with no supplementary groups, and its
//!   directory is handed back to the server afterwards;
//! * its directory is private (mode 0700): another worker running at the
//!   same time can neither list it nor read a file in it;
//! * it cannot write outside its own directory, not even to a world-writable
//!   one, while its directory, its working directory and `/dev/null` work;
//! * it is pid 1 of its own pid namespace; its IPC, UTS and network
//!   namespaces differ from the server's, its hostname is `maxima`, and its
//!   network namespace has no interface but `lo`;
//! * `/proc/self/status` shows `Seccomp: 2` and `NoNewPrivs: 1`;
//! * the resource limits have the configured values, and the file-size limit
//!   is enforced;
//! * it is in its worker cgroup, and exceeding the memory limit is noticed as
//!   an out-of-memory kill;
//! * killing the confinement reaches processes it started in the background.
//!
//! How a script is started is a [`Launcher`]. [`ExecLauncher`] starts it the
//! way the exec spawner starts workers; the pool crate's fork launcher starts
//! it through an SBCL mother, and the same checks must pass. The test suite
//! and `maximapool sandbox-check` both run this module.

use crate::{Confinement, Isolation, Limits, Profile, Sandbox};
use serde::Serialize;
use std::future::Future;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};
use tokio::process::Command;

/// Starts a check script, `/bin/sh -c script`, confined with `profile`.
/// `dir` is its working directory and its only writable directory.
pub trait Launcher: Send + Sync {
    fn launch<'a>(
        &'a self,
        profile: &'a Profile,
        script: &'a str,
        dir: &'a Path,
        env: &'a [(String, String)],
    ) -> Pin<Box<dyn Future<Output = Result<Launched, String>> + Send + 'a>>;
}

/// A started check script.
pub struct Launched {
    pub stdout: Box<dyn AsyncRead + Send + Unpin>,
    pub stderr: Box<dyn AsyncRead + Send + Unpin>,
    /// Resolves once the script has exited, with whether it succeeded.
    pub exit: Pin<Box<dyn Future<Output = bool> + Send>>,
    pub guard: Box<dyn Confinement>,
}

/// Starts scripts the way the exec spawner starts workers.
pub struct ExecLauncher<'s>(pub &'s dyn Isolation);

impl Launcher for ExecLauncher<'_> {
    fn launch<'a>(
        &'a self,
        profile: &'a Profile,
        script: &'a str,
        dir: &'a Path,
        env: &'a [(String, String)],
    ) -> Pin<Box<dyn Future<Output = Result<Launched, String>> + Send + 'a>> {
        Box::pin(async move {
            let mut cmd = Command::new("/bin/sh");
            cmd.arg("-c")
                .arg(script)
                .current_dir(dir)
                .envs(env.iter().map(|(k, v)| (k, v)))
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            let guard = self
                .0
                .confine(&mut cmd, profile, &[dir.to_path_buf()])
                .map_err(|e| format!("confine: {e}"))?;
            let mut child = cmd
                .spawn()
                .map_err(|e| format!("spawn: {}", guard.spawn_error(e)))?;
            let stdout = child.stdout.take().expect("piped stdout");
            let stderr = child.stderr.take().expect("piped stderr");
            Ok(Launched {
                stdout: Box::new(stdout),
                stderr: Box::new(stderr),
                exit: Box::pin(async move { child.wait().await.is_ok_and(|s| s.success()) }),
                guard,
            })
        })
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "result", content = "detail", rename_all = "lowercase")]
pub enum Outcome {
    Pass,
    Fail(String),
    Skipped(String),
}

#[derive(Debug, Clone, Serialize)]
pub struct CheckResult {
    pub name: &'static str,
    pub outcome: Outcome,
}

#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub checks: Vec<CheckResult>,
}

impl Report {
    pub fn failures(&self) -> Vec<&CheckResult> {
        self.checks
            .iter()
            .filter(|c| matches!(c.outcome, Outcome::Fail(_)))
            .collect()
    }
}

struct Ctx<'a> {
    launcher: &'a dyn Launcher,
    scratch: PathBuf,
    n: usize,
}

struct Run {
    stdout: String,
    stderr: String,
    success: bool,
    guard: Box<dyn Confinement>,
    writable: PathBuf,
}

impl Ctx<'_> {
    fn fresh_dir(&mut self, what: &str) -> PathBuf {
        self.n += 1;
        let d = self.scratch.join(format!("{}-{what}", self.n));
        std::fs::create_dir_all(&d).expect("scratch dir");
        d
    }

    async fn sh(
        &mut self,
        name: &str,
        script: &str,
        profile: &Profile,
        env: &[(&str, &Path)],
    ) -> Result<Run, String> {
        let w = self.fresh_dir(name);
        let mut vars = vec![("W".to_string(), w.to_string_lossy().into_owned())];
        vars.extend(
            env.iter()
                .map(|(k, v)| (k.to_string(), v.to_string_lossy().into_owned())),
        );
        let mut p = self.launcher.launch(profile, script, &w, &vars).await?;
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let finished = tokio::time::timeout(Duration::from_secs(60), async {
            let _ = tokio::join!(
                p.stdout.read_to_end(&mut out),
                p.stderr.read_to_end(&mut err)
            );
            (&mut p.exit).await
        })
        .await;
        let success = finished.map_err(|_| "timed out".to_string())?;
        let mut stderr = String::from_utf8_lossy(&err).into_owned();
        if let Some(step) = p.guard.failed_step().filter(|_| !success) {
            stderr.push_str(&format!("sandbox step failed: {step}\n"));
        }
        Ok(Run {
            stdout: String::from_utf8_lossy(&out).into_owned(),
            stderr,
            success,
            guard: p.guard,
            writable: w,
        })
    }
}

async fn private_dirs(ctx: &mut Ctx<'_>, worker: &Profile) -> Outcome {
    use std::os::unix::fs::PermissionsExt;
    let a_dir = ctx.fresh_dir("private-a");
    let mode = |p: &Path| {
        std::fs::metadata(p)
            .map(|m| m.permissions().mode() & 0o7777)
            .unwrap_or(0)
    };
    let before = mode(&a_dir);
    let vars = vec![("W".to_string(), a_dir.to_string_lossy().into_owned())];
    let mut a = match ctx
        .launcher
        .launch(
            worker,
            "echo secret > \"$W/answer\" && echo ready; sleep 30",
            &a_dir,
            &vars,
        )
        .await
    {
        Ok(a) => a,
        Err(e) => return Outcome::Fail(format!("worker A: {e}")),
    };
    let mut line = String::new();
    let ready = tokio::time::timeout(
        Duration::from_secs(30),
        BufReader::new(&mut a.stdout).read_line(&mut line),
    )
    .await;
    if !matches!(ready, Ok(Ok(_))) || line.trim() != "ready" {
        return Outcome::Fail(format!("worker A did not get ready: {line:?}"));
    }
    let during = mode(&a_dir);
    let script = "stat -c '%a %u' \"$W\"; \
                  ls \"$OTHER\" >/dev/null 2>&1 && echo LISTED; \
                  cat \"$OTHER/answer\" 2>/dev/null; echo end";
    let b = ctx
        .sh("private-b", script, worker, &[("OTHER", &a_dir)])
        .await;
    a.guard.kill();
    drop(a);
    let after = mode(&a_dir);
    match b {
        Ok(run) => {
            let uid = run.guard.uid().unwrap_or(u32::MAX);
            let own = run.stdout.lines().next().unwrap_or("").to_string();
            pass_if(
                run.success
                    && own == format!("700 {uid}")
                    && during == 0o700
                    && after == before
                    && !run.stdout.contains("LISTED")
                    && !run.stdout.contains("secret"),
                || {
                    format!(
                        "own directory {own:?} (expected \"700 {uid}\"), A's mode during {during:o}, \
                         after {after:o} (was {before:o}); B saw: {:?} {}",
                        run.stdout, run.stderr
                    )
                },
            )
        }
        Err(e) => Outcome::Fail(format!("worker B: {e}")),
    }
}

fn own_ns(kind: &str) -> String {
    std::fs::read_link(format!("/proc/self/ns/{kind}"))
        .map(|p| p.display().to_string())
        .unwrap_or_default()
}

fn status_field(text: &str, key: &str) -> Option<String> {
    text.lines()
        .find_map(|l| l.strip_prefix(key).map(|v| v.trim().to_string()))
}

fn limit_soft(limits: &str, name: &str) -> Option<String> {
    limits.lines().find(|l| l.starts_with(name)).and_then(|l| {
        l[name.len()..]
            .split_whitespace()
            .next()
            .map(str::to_string)
    })
}

macro_rules! check {
    ($results:ident, $name:expr, $body:expr) => {{
        let outcome: Outcome = $body;
        $results.push(CheckResult {
            name: $name,
            outcome,
        });
    }};
}

fn pass_if(cond: bool, detail: impl FnOnce() -> String) -> Outcome {
    if cond {
        Outcome::Pass
    } else {
        Outcome::Fail(detail())
    }
}

fn skipped(layer: &str) -> Outcome {
    Outcome::Skipped(format!("{layer} is not active"))
}

/// Runs every check. `scratch` must be an empty directory the server can
/// write to (and, for the uid checks, chown).
pub async fn run(sandbox: &Sandbox, scratch: &Path) -> Report {
    run_with(sandbox, &ExecLauncher(sandbox), scratch).await
}

/// Runs every check, starting the scripts with `launcher`, which must use
/// `sandbox`'s isolation.
pub async fn run_with(sandbox: &Sandbox, launcher: &dyn Launcher, scratch: &Path) -> Report {
    let mut ctx = Ctx {
        launcher,
        scratch: scratch.to_path_buf(),
        n: 0,
    };
    let a = sandbox.active().clone();
    let mut r = Vec::new();
    let worker = Profile::Worker;

    // Basic operation.
    check!(
        r,
        "runs",
        match ctx.sh("runs", "echo ok", &worker, &[]).await {
            Ok(run) => pass_if(run.success && run.stdout.trim() == "ok", || run
                .stderr
                .clone()),
            Err(e) => Outcome::Fail(e),
        }
    );

    // Workers cannot see into each other's directories: worker A writes a
    // file and stays running while worker B tries to list A's directory
    // and read the file. Each directory is private (0700) to its worker
    // during the lease, and gets its mode back afterwards.
    check!(
        r,
        "private_dirs",
        if !a.separate_uids {
            skipped("separate_uids")
        } else {
            private_dirs(&mut ctx, &worker).await
        }
    );

    // Uids, and ownership of the writable directory going back.
    check!(
        r,
        "separate_uids",
        if !a.separate_uids {
            skipped("separate_uids")
        } else {
            match ctx
                .sh(
                    "uids",
                    "id -u; id -G; touch \"$W/made-by-worker\"",
                    &worker,
                    &[],
                )
                .await
            {
                Ok(run) => {
                    let uid = run.guard.uid().unwrap_or(u32::MAX).to_string();
                    let lines: Vec<&str> = run.stdout.lines().collect();
                    let ok =
                        lines.first() == Some(&uid.as_str()) && lines.get(1) == Some(&uid.as_str());
                    let made = run.writable.join("made-by-worker");
                    let owner_during = std::fs::metadata(&made).map(|m| m.uid()).unwrap_or(0);
                    drop(run.guard);
                    let owner_after = std::fs::metadata(&made)
                        .map(|m| m.uid())
                        .unwrap_or(u32::MAX);
                    let me = unsafe { libc::geteuid() };
                    pass_if(
                        ok && owner_during.to_string() == uid && owner_after == me,
                        || {
                            format!(
                                "expected uid/gid {uid}, got {:?}; file owner during {owner_during}, after {owner_after}",
                                lines
                            )
                        },
                    )
                }
                Err(e) => Outcome::Fail(e),
            }
        }
    );

    // Read-only file system outside the writable directory.
    check!(
        r,
        "mount_namespace",
        if !a.mount_namespace {
            skipped("mount_namespace")
        } else {
            let outside = ctx.fresh_dir("outside");
            let _ = std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o777));
            let script = "touch \"$OUT/x\" 2>/dev/null && echo OUTSIDE-WRITABLE; \
                      touch \"$W/y\" && echo INSIDE-OK; \
                      echo hi > /dev/null && echo DEVNULL-OK; \
                      touch ./z && echo CWD-OK";
            match ctx.sh("mount", script, &worker, &[("OUT", &outside)]).await {
                Ok(run) => {
                    let o = &run.stdout;
                    pass_if(
                        !o.contains("OUTSIDE-WRITABLE")
                            && o.contains("INSIDE-OK")
                            && o.contains("DEVNULL-OK")
                            && o.contains("CWD-OK"),
                        || format!("stdout: {o:?} stderr: {:?}", run.stderr),
                    )
                }
                Err(e) => Outcome::Fail(e),
            }
        }
    );

    for (name, kind, on) in [
        ("pid_namespace", "pid", a.pid_namespace),
        ("ipc_namespace", "ipc", a.ipc_namespace),
        ("uts_namespace", "uts", a.uts_namespace),
        ("net_namespace", "net", a.net_namespace),
    ] {
        check!(
            r,
            name,
            if !on {
                skipped(name)
            } else {
                let script = format!(
                    "readlink /proc/self/ns/{kind}; echo $$; cat /proc/sys/kernel/hostname; \
                 tail -n +3 /proc/net/dev | cut -d: -f1 | tr -d ' ' | tr '\\n' ','; echo"
                );
                match ctx.sh(name, &script, &worker, &[]).await {
                    Ok(run) => {
                        let l: Vec<&str> = run.stdout.lines().collect();
                        let differs = l
                            .first()
                            .is_some_and(|ns| !ns.is_empty() && *ns != own_ns(kind));
                        let extra = match kind {
                            "pid" => l.get(1) == Some(&"1"),
                            "uts" => l.get(2) == Some(&"maxima"),
                            "net" => l
                                .get(3)
                                .is_some_and(|ifs| ifs.trim_end_matches(',') == "lo"),
                            _ => true,
                        };
                        pass_if(differs && extra, || format!("saw {l:?}"))
                    }
                    Err(e) => Outcome::Fail(e),
                }
            }
        );
    }

    let status = ctx
        .sh(
            "status",
            "cat /proc/self/status; cat /proc/self/limits; cat /proc/self/cgroup",
            &worker,
            &[],
        )
        .await;
    match status {
        Ok(run) => {
            let s = &run.stdout;
            check!(
                r,
                "seccomp",
                if !a.seccomp {
                    skipped("seccomp")
                } else {
                    let v = status_field(s, "Seccomp:");
                    pass_if(v.as_deref() == Some("2"), || format!("Seccomp: {v:?}"))
                }
            );
            check!(
                r,
                "no_new_privs",
                if !a.no_new_privs {
                    skipped("no_new_privs")
                } else {
                    let v = status_field(s, "NoNewPrivs:");
                    pass_if(v.as_deref() == Some("1"), || format!("NoNewPrivs: {v:?}"))
                }
            );
            check!(
                r,
                "rlimits",
                if !a.rlimits {
                    skipped("rlimits")
                } else {
                    let l = sandbox.settings().limits(&worker);
                    let files = limit_soft(s, "Max open files");
                    let fsize = limit_soft(s, "Max file size");
                    let cpu = limit_soft(s, "Max cpu time");
                    let core = limit_soft(s, "Max core file size");
                    pass_if(
                        files == Some(l.nofile.to_string())
                            && fsize == Some(l.fsize.to_string())
                            && cpu == Some(l.cpu_seconds.to_string())
                            && core.as_deref() == Some("0"),
                        || format!("files {files:?} fsize {fsize:?} cpu {cpu:?} core {core:?}"),
                    )
                }
            );
            check!(
                r,
                "cgroups",
                if !a.cgroups {
                    skipped("cgroups")
                } else {
                    let expected = run
                        .guard
                        .cgroup()
                        .and_then(|p| p.strip_prefix("/sys/fs/cgroup").ok())
                        .map(|p| format!("0::/{}", p.display()));
                    let seen = s.lines().find(|l| l.starts_with("0::")).map(str::to_string);
                    pass_if(expected.is_some() && seen == expected, || {
                        format!("expected {expected:?}, saw {seen:?}")
                    })
                }
            );
        }
        Err(e) => {
            for n in ["seccomp", "no_new_privs", "rlimits", "cgroups"] {
                check!(r, n, Outcome::Fail(e.clone()));
            }
        }
    }

    // A file size limit is enforced, not just set.
    check!(
        r,
        "rlimit_fsize_enforced",
        if !a.rlimits {
            skipped("rlimits")
        } else {
            let mut l = sandbox.settings().limits(&worker);
            l.fsize = 1 << 20;
            match ctx
                .sh(
                    "fsize",
                    "head -c 3000000 /dev/zero > \"$W/big\"; wc -c < \"$W/big\"",
                    &Profile::Custom(l),
                    &[],
                )
                .await
            {
                Ok(run) => {
                    let size: u64 = run.stdout.trim().parse().unwrap_or(u64::MAX);
                    pass_if(size <= 1 << 20, || format!("wrote {size} bytes"))
                }
                Err(e) => Outcome::Fail(e),
            }
        }
    );

    // The memory limit is enforced and the OOM kill is noticed.
    check!(
        r,
        "cgroup_memory_enforced",
        if !a.cgroups {
            skipped("cgroups")
        } else {
            let mut l: Limits = sandbox.settings().limits(&worker);
            l.memory_max = Some(32 << 20);
            // tail must keep a "line" without newlines whole: 300 MB of it.
            match ctx
                .sh(
                    "oom",
                    "head -c 300000000 /dev/zero | tail -n 1 > /dev/null; echo survived",
                    &Profile::Custom(l),
                    &[],
                )
                .await
            {
                Ok(run) => pass_if(run.guard.oom_killed(), || {
                    format!("not OOM-killed; stdout {:?}", run.stdout)
                }),
                Err(e) => Outcome::Fail(e),
            }
        }
    );

    // kill() reaches background processes too.
    check!(
        r,
        "kill_reaches_all",
        if !(a.cgroups || a.separate_uids) {
            Outcome::Skipped(
                "needs cgroups or separate_uids; otherwise the caller kills the process group"
                    .into(),
            )
        } else {
            kill_check(&mut ctx).await
        }
    );

    let _ = std::fs::remove_dir_all(scratch);
    let _ = std::fs::create_dir_all(scratch);
    Report { checks: r }
}

async fn kill_check(ctx: &mut Ctx<'_>) -> Outcome {
    let w = ctx.fresh_dir("kill");
    let script = "sleep 300 & sleep 300 & echo started; wait";
    let p = match ctx.launcher.launch(&Profile::Worker, script, &w, &[]).await {
        Ok(p) => p,
        Err(e) => return Outcome::Fail(e),
    };
    let guard = p.guard;
    let mut lines = BufReader::new(p.stdout).lines();
    match tokio::time::timeout(Duration::from_secs(10), lines.next_line()).await {
        Ok(Ok(Some(l))) if l == "started" => {}
        other => return Outcome::Fail(format!("did not start: {other:?}")),
    }
    guard.kill();
    if tokio::time::timeout(Duration::from_secs(5), p.exit)
        .await
        .is_err()
    {
        return Outcome::Fail("the shell survived kill()".into());
    }
    let mut survivors = false;
    for _ in 0..100 {
        survivors = match (guard.cgroup(), guard.uid()) {
            (Some(cg), _) => {
                std::fs::read_to_string(cg.join("cgroup.procs")).is_ok_and(|p| !p.trim().is_empty())
            }
            (None, Some(uid)) => crate::uids::uid_has_processes(uid),
            _ => false,
        };
        if !survivors {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    pass_if(!survivors, || "background processes survived kill()".into())
}
