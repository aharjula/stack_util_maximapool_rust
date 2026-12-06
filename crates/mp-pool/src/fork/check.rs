// SPDX-License-Identifier: GPL-3.0-or-later
//! The sandbox conformance checks through a mother.
//!
//! [`mp_sandbox::conformance`] proves each isolation layer by running small
//! shell scripts inside the sandbox. [`ForkLauncher`] starts each script the
//! way the fork spawner starts a worker: a child forked by the mother applies
//! the worker's sandbox plan and then, instead of returning to the Maxima
//! REPL, executes the script. The checks therefore prove the sandbox that
//! forked workers get, which is set up by the mother's Lisp code rather than
//! by the server. `maximapool sandbox-check --fork ENDPOINT` uses this.
//!
//! A forked child is not the server's own child, so its exit status cannot be
//! collected with `wait`. The launcher wraps the script so that it writes its
//! exit status into its directory, and learns that the process ended from its
//! pidfd becoming readable.

use super::{ChildStdio, Mother};
use mp_sandbox::conformance::{Launched, Launcher};
use mp_sandbox::{Isolation, Profile};
use std::future::Future;
use std::os::fd::{FromRawFd, OwnedFd};
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use tokio::net::unix::pipe;

/// A [`Launcher`](mp_sandbox::conformance::Launcher) that starts each
/// check script through a mother.
pub struct ForkLauncher {
    /// The mother of the image under test.
    pub mother: Mother,
    /// The sandbox whose plan each child applies.
    pub isolation: Arc<dyn Isolation>,
}

/// Where a script's exit status is written: a forked child is the
/// mother's, so its status cannot be waited for here.
const EXIT_FILE: &str = ".maximapool-exit";

impl Launcher for ForkLauncher {
    fn launch<'a>(
        &'a self,
        profile: &'a Profile,
        script: &'a str,
        dir: &'a Path,
        env: &'a [(String, String)],
    ) -> Pin<Box<dyn Future<Output = Result<Launched, String>> + Send + 'a>> {
        Box::pin(async move {
            let (guard, mut plan) = self
                .isolation
                .confine_fork(profile, &[dir.to_path_buf()], dir)
                .map_err(|e| format!("confine: {e}"))?;
            plan.env.extend(env.iter().cloned());
            let (stdin_r, stdin_w) = pipe_pair()?;
            drop(stdin_w); // no input: stdin reads end of file
            let (stdout_r, stdout_w) = pipe_pair()?;
            let (stderr_r, stderr_w) = pipe_pair()?;
            let exit_file = dir.join(EXIT_FILE);
            // The trap runs in the script's own shell, which stays pid 1 of
            // its pid namespace, as the checks expect.
            let wrapped = format!(
                "trap 'echo $? > {}' EXIT\n{script}",
                shell_quote(&exit_file.to_string_lossy())
            );
            let argv = ["/bin/sh".to_string(), "-c".to_string(), wrapped];
            let pid = self
                .mother
                .fork(
                    plan,
                    ChildStdio {
                        stdin: stdin_r,
                        stdout: stdout_w,
                        stderr: Some(stderr_w),
                    },
                    Some(&argv),
                )
                .await
                .map_err(|e| e.to_string())?;
            let pidfd = super::pidfd_open(pid);
            let stdout = pipe::Receiver::from_owned_fd(stdout_r).map_err(|e| e.to_string())?;
            let stderr = pipe::Receiver::from_owned_fd(stderr_r).map_err(|e| e.to_string())?;
            let exit = async move {
                if let Some(fd) = pidfd {
                    // SAFETY: the AsyncFd owns the pidfd for its lifetime.
                    if let Ok(fd) =
                        unsafe { AsyncFd::register_with_interest(fd, Interest::READABLE) }
                    {
                        // A pidfd becomes readable when the process exits.
                        let _ = fd.readable().await;
                    }
                }
                std::fs::read_to_string(&exit_file).is_ok_and(|s| s.trim() == "0")
            };
            Ok(Launched {
                stdout: Box::new(stdout),
                stderr: Box::new(stderr),
                exit: Box::pin(exit),
                guard,
            })
        })
    }
}

fn pipe_pair() -> Result<(OwnedFd, OwnedFd), String> {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: pipe2 fills both descriptors, which we then own.
    unsafe {
        if libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) < 0 {
            return Err(format!("pipe: {}", std::io::Error::last_os_error()));
        }
        Ok((OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])))
    }
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}
