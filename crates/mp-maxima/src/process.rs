// SPDX-License-Identifier: GPL-3.0-or-later
//! Running a short-lived, confined Maxima process: feed it a script on
//! standard input, collect its output, and kill its whole process tree if it
//! overruns its time limit. Used for probes, image builds and smoke tests;
//! pool workers are long-lived and handled by the `mp-pool` crate.

use mp_sandbox::{Isolation, Profile};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

/// The search path every Maxima process gets.
pub const MAXIMA_PATH: &str = "/usr/local/bin:/usr/bin:/bin";

/// The locale every Maxima process gets. STACK needs Unicode strings with
/// UTF-8 input and output. SBCL and GCL provide that whatever the locale,
/// but CLISP chooses its encoding from the locale each time it starts, and
/// under `C` or no locale it reads and writes non-ASCII text as `?`.
pub const MAXIMA_LANG: &str = "C.UTF-8";

/// Gives `cmd` the environment of a Maxima process: nothing from the
/// server's own environment but [`MAXIMA_PATH`] and [`MAXIMA_LANG`], so
/// that probes, image builds, smoke tests and workers all run alike,
/// whatever the service was started with.
pub fn maxima_env(cmd: &mut Command) -> &mut Command {
    cmd.env_clear()
        .env("PATH", MAXIMA_PATH)
        .env("LANG", MAXIMA_LANG)
}

#[derive(Debug)]
pub struct RunOutput {
    /// stdout and stderr, interleaved in arrival order per stream (stderr is
    /// appended after stdout).
    pub output: String,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    /// The memory limit was hit (only known with cgroups).
    pub oom_killed: bool,
}

/// How a process is confined: the isolation, its profile and the only
/// directories it may write to.
pub struct Confine<'a> {
    pub isolation: &'a dyn Isolation,
    pub profile: Profile,
    pub writable: Vec<PathBuf>,
}

/// Runs `cmd` confined, with `stdin_script` written to its stdin, which is
/// then closed. On timeout the whole process tree is killed: through the
/// confinement (cgroup or uid) and the process group, so that helpers such as
/// gnuplot do not linger.
pub async fn run_with_input(
    mut cmd: Command,
    stdin_script: &str,
    timeout: Duration,
    confine: &Confine<'_>,
) -> std::io::Result<RunOutput> {
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    let guard = confine
        .isolation
        .confine(&mut cmd, &confine.profile, &confine.writable)?;
    let mut child = cmd.spawn().map_err(|e| guard.spawn_error(e))?;
    let pid = child.id();

    let mut stdin = child.stdin.take().expect("piped stdin");
    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");
    let script = stdin_script.to_owned();

    let work = async {
        let writer = async move {
            // The process may exit before reading everything; that is not
            // our error to report, its output will tell.
            let _ = stdin.write_all(script.as_bytes()).await;
            let _ = stdin.shutdown().await;
        };
        let mut out = Vec::new();
        let mut err = Vec::new();
        let (_, r1, r2) = tokio::join!(
            writer,
            stdout.read_to_end(&mut out),
            stderr.read_to_end(&mut err)
        );
        r1?;
        r2?;
        let status = child.wait().await?;
        out.extend_from_slice(&err);
        Ok::<_, std::io::Error>((out, status))
    };

    match tokio::time::timeout(timeout, work).await {
        Ok(res) => {
            let (out, status) = res?;
            kill_group(pid);
            let oom_killed = guard.oom_killed();
            drop(guard);
            Ok(RunOutput {
                output: String::from_utf8_lossy(&out).into_owned(),
                exit_code: status.code(),
                timed_out: false,
                oom_killed,
            })
        }
        Err(_) => {
            guard.kill();
            kill_group(pid);
            drop(guard);
            Ok(RunOutput {
                output: String::new(),
                exit_code: None,
                timed_out: true,
                oom_killed: false,
            })
        }
    }
}

/// Kills the process group led by `pid`, ignoring "no such process".
pub fn kill_group(pid: Option<u32>) {
    if let Some(pid) = pid.and_then(|p| i32::try_from(p).ok()) {
        // SAFETY: killpg has no memory-safety preconditions.
        unsafe {
            libc::killpg(pid, libc::SIGKILL);
        }
    }
}

/// The last `n` lines of `text`, for error messages.
pub fn tail(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

/// Quotes a string as a Maxima string literal.
pub fn maxima_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        if c == '"' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use mp_sandbox::NoIsolation;

    fn none() -> Confine<'static> {
        Confine {
            isolation: &NoIsolation,
            profile: Profile::Worker,
            writable: Vec::new(),
        }
    }

    #[tokio::test]
    async fn feeds_stdin_and_collects_output() {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg("cat; echo err >&2");
        let r = run_with_input(cmd, "hello\n", Duration::from_secs(5), &none())
            .await
            .unwrap();
        assert_eq!(r.output, "hello\nerr\n");
        assert_eq!(r.exit_code, Some(0));
    }

    #[tokio::test]
    async fn timeout_kills_the_group() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("late");
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(format!("(sleep 1; touch {}) & sleep 10", marker.display()));
        let r = run_with_input(cmd, "", Duration::from_millis(200), &none())
            .await
            .unwrap();
        assert!(r.timed_out);
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(!marker.exists(), "background child survived the timeout");
    }

    #[test]
    fn quoting() {
        assert_eq!(maxima_string(r#"a"b\c"#), r#""a\"b\\c""#);
    }
}
