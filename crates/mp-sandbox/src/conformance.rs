// SPDX-License-Identifier: GPL-3.0-or-later
//! Checks that the active isolation layers really hold, by running small
//! shell scripts inside the sandbox and inspecting what they can see and do.
//!
//! Used by the test suite, by `maximapool sandbox-check`, and later against
//! the SBCL fork spawner, which must pass the same checks.

use crate::{Confinement, Isolation, Limits, Profile, Sandbox};
use serde::Serialize;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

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
    sandbox: &'a Sandbox,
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
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg(script).current_dir(&w).env("W", &w);
        for (k, v) in env {
            cmd.env(k, v);
        }
        let guard = self
            .sandbox
            .confine(&mut cmd, profile, std::slice::from_ref(&w))
            .map_err(|e| format!("confine: {e}"))?;
        let out = tokio::time::timeout(Duration::from_secs(60), cmd.output())
            .await
            .map_err(|_| "timed out".to_string())?
            .map_err(|e| format!("spawn: {}", guard.spawn_error(e)))?;
        Ok(Run {
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            success: out.status.success(),
            guard,
            writable: w,
        })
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
    let mut ctx = Ctx {
        sandbox,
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
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c")
        .arg("sleep 300 & sleep 300 & echo started; wait")
        .current_dir(&w)
        .stdout(Stdio::piped())
        .kill_on_drop(true);
    let guard = match ctx
        .sandbox
        .confine(&mut cmd, &Profile::Worker, std::slice::from_ref(&w))
    {
        Ok(g) => g,
        Err(e) => return Outcome::Fail(format!("confine: {e}")),
    };
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return Outcome::Fail(format!("spawn: {}", guard.spawn_error(e))),
    };
    let mut lines = BufReader::new(child.stdout.take().expect("stdout")).lines();
    match tokio::time::timeout(Duration::from_secs(10), lines.next_line()).await {
        Ok(Ok(Some(l))) if l == "started" => {}
        other => return Outcome::Fail(format!("did not start: {other:?}")),
    }
    guard.kill();
    if tokio::time::timeout(Duration::from_secs(5), child.wait())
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
