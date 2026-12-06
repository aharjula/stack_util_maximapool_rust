// SPDX-License-Identifier: GPL-3.0-or-later
//! A minimal init for running as PID 1 in a container.
//!
//! PID 1 inherits every orphaned process and must reap it, and the kernel
//! gives it no default signal actions. `docker --init` (tini) would solve
//! both, but it shares the container's cgroup, which the cgroup setup does
//! not allow. So the server does it itself: PID 1 forks, the child runs the
//! server, and PID 1 only reaps children and forwards signals to the
//! server. It exits with the server's exit status. The cgroup setup moves
//! it into `supervisor/` along with the server.

use std::process::ExitCode;

/// If this process is PID 1, forks. Returns `None` in the child (or when
/// not PID 1), which goes on to run the server, and the server's exit
/// status in PID 1. Must be called while single-threaded.
pub fn fork_if_pid1() -> Option<ExitCode> {
    if std::process::id() != 1 {
        return None;
    }
    // SAFETY: single-threaded; plain signal and process syscalls.
    unsafe {
        let mut all: libc::sigset_t = std::mem::zeroed();
        libc::sigfillset(&mut all);
        let mut old: libc::sigset_t = std::mem::zeroed();
        libc::sigprocmask(libc::SIG_SETMASK, &all, &mut old);
        let child = libc::fork();
        if child <= 0 {
            libc::sigprocmask(libc::SIG_SETMASK, &old, std::ptr::null_mut());
            if child < 0 {
                eprintln!(
                    "warning: running as PID 1 without an init process: fork failed: {}",
                    std::io::Error::last_os_error()
                );
            }
            return None;
        }
        loop {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            let sig = libc::sigwaitinfo(&all, &mut info);
            if sig < 0 {
                continue;
            }
            if sig != libc::SIGCHLD {
                libc::kill(child, sig);
                continue;
            }
            loop {
                let mut status = 0;
                let pid = libc::waitpid(-1, &mut status, libc::WNOHANG);
                if pid <= 0 {
                    break;
                }
                if pid == child {
                    let code = if libc::WIFEXITED(status) {
                        libc::WEXITSTATUS(status)
                    } else {
                        128 + libc::WTERMSIG(status)
                    };
                    return Some(ExitCode::from(code as u8));
                }
            }
        }
    }
}
