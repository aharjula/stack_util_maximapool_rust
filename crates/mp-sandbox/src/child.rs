// SPDX-License-Identifier: GPL-3.0-or-later
//! What runs in the child between `fork` and `exec`.
//!
//! Everything is prepared in the parent; here only system calls are made on
//! that data (no allocation, no locks), as required after forking a
//! multi-threaded process. Order matters:
//!
//! 1. join the worker cgroup (before anything can fork),
//! 2. `unshare` the namespaces,
//! 3. with a pid namespace: fork once more; the intermediate process drops
//!    its privileges, closes all descriptors and waits, relaying the exit
//!    status, while the grandchild (pid 1 of the namespace) carries on,
//! 4. mounts: everything read-only and nosuid, except the writable
//!    directories; a fresh `/proc` for the pid namespace; `chdir` again so
//!    the working directory refers to the new mounts,
//! 5. hostname,
//! 6. drop to the worker uid/gid,
//! 7. rlimits, `no_new_privs`, and finally seccomp (which forbids several of
//!    the calls above).
//!
//! `pre_exec` can only hand an errno back to the parent. So that a failure
//! says which step failed, the child first writes that step's code to the
//! plan's report pipe; [`read_failed_step`] reads it on the parent's side.

use libc::{c_int, c_ulong, rlim_t, sock_filter, sock_fprog};
use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};

/// The steps of [`ChildPlan::apply`] that can fail, as written to the report
/// pipe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Step {
    JoinCgroup = 1,
    Unshare,
    ForkPidNamespace,
    MakeMountsPrivate,
    BindWritable,
    MakeReadOnly,
    MakeWritable,
    MountProc,
    Chdir,
    SetHostname,
    SetGroups,
    SetGid,
    SetUid,
    GetRlimit,
    SetRlimit,
    NoNewPrivs,
    Seccomp,
}

impl Step {
    const ALL: [Step; 17] = [
        Step::JoinCgroup,
        Step::Unshare,
        Step::ForkPidNamespace,
        Step::MakeMountsPrivate,
        Step::BindWritable,
        Step::MakeReadOnly,
        Step::MakeWritable,
        Step::MountProc,
        Step::Chdir,
        Step::SetHostname,
        Step::SetGroups,
        Step::SetGid,
        Step::SetUid,
        Step::GetRlimit,
        Step::SetRlimit,
        Step::NoNewPrivs,
        Step::Seccomp,
    ];

    pub(crate) fn from_code(code: u8) -> Option<Step> {
        Step::ALL.into_iter().find(|s| *s as u8 == code)
    }

    /// What the step does, naming the system call.
    pub(crate) fn describe(self) -> &'static str {
        match self {
            Step::JoinCgroup => "joining the worker cgroup (write to cgroup.procs)",
            Step::Unshare => "creating the namespaces (unshare)",
            Step::ForkPidNamespace => "starting pid 1 of the pid namespace (fork)",
            Step::MakeMountsPrivate => "making the mounts private (mount MS_PRIVATE)",
            Step::BindWritable => "bind-mounting a writable directory (mount MS_BIND)",
            Step::MakeReadOnly => "making the file system read-only (mount_setattr)",
            Step::MakeWritable => "making a writable directory writable (mount_setattr)",
            Step::MountProc => "mounting /proc for the pid namespace (mount proc)",
            Step::Chdir => "entering the working directory (chdir)",
            Step::SetHostname => "setting the hostname (sethostname)",
            Step::SetGroups => "dropping supplementary groups (setgroups)",
            Step::SetGid => "switching to the worker gid (setresgid)",
            Step::SetUid => "switching to the worker uid (setresuid)",
            Step::GetRlimit => "reading a resource limit (getrlimit)",
            Step::SetRlimit => "setting a resource limit (setrlimit)",
            Step::NoNewPrivs => "setting no_new_privs (prctl)",
            Step::Seccomp => "installing the seccomp filter (prctl)",
        }
    }
}

/// The report pipe of one confinement: the child writes the code of the
/// step that failed. Both ends are close-on-exec and non-blocking.
#[derive(Debug)]
pub(crate) struct ReportPipe {
    pub read: OwnedFd,
    pub write: OwnedFd,
}

impl ReportPipe {
    pub(crate) fn new() -> io::Result<ReportPipe> {
        use std::os::fd::FromRawFd;
        let mut fds = [0 as c_int; 2];
        // SAFETY: pipe2 fills both descriptors, which we then own.
        unsafe {
            check(libc::pipe2(
                fds.as_mut_ptr(),
                libc::O_CLOEXEC | libc::O_NONBLOCK,
            ))?;
            Ok(ReportPipe {
                read: OwnedFd::from_raw_fd(fds[0]),
                write: OwnedFd::from_raw_fd(fds[1]),
            })
        }
    }
}

/// The step a failed child reported, if any. The child writes it before
/// it hands its errno to the parent, so once `spawn` has failed, the code is
/// already in the pipe.
pub(crate) fn read_failed_step(read: &OwnedFd) -> Option<Step> {
    let mut b = 0u8;
    // SAFETY: a one-byte read into a local.
    let n = unsafe { libc::read(read.as_raw_fd(), (&raw mut b).cast(), 1) };
    if n == 1 { Step::from_code(b) } else { None }
}

const AT_RECURSIVE: c_int = 0x8000;
const MOUNT_ATTR_RDONLY: u64 = 0x1;
const MOUNT_ATTR_NOSUID: u64 = 0x2;

#[repr(C)]
struct MountAttr {
    attr_set: u64,
    attr_clr: u64,
    propagation: u64,
    userns_fd: u64,
}

#[derive(Debug, Default)]
pub(crate) struct ChildPlan {
    pub cgroup_procs_fd: Option<c_int>,
    /// `CLONE_NEW*` flags except `CLONE_NEWPID`.
    pub unshare_flags: c_int,
    pub pid_namespace: bool,
    pub mount: Option<MountPlan>,
    pub hostname: Option<CString>,
    pub cwd: Option<CString>,
    pub ids: Option<(libc::uid_t, libc::gid_t)>,
    pub rlimits: Vec<(c_int, rlim_t)>,
    pub no_new_privs: bool,
    pub seccomp: Option<Vec<sock_filter>>,
    /// Write end of the report pipe.
    pub report: Option<OwnedFd>,
}

#[derive(Debug)]
pub(crate) struct MountPlan {
    pub writable: Vec<CString>,
    pub mount_proc: bool,
}

fn check(r: c_int) -> io::Result<()> {
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn check_l(r: libc::c_long) -> io::Result<()> {
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

impl ChildPlan {
    /// # Safety
    /// Must only be called in a freshly forked child, before `exec`.
    pub(crate) unsafe fn apply(&self) -> io::Result<()> {
        let mut step = Step::JoinCgroup;
        // SAFETY: as for this function.
        let r = unsafe { self.run(&mut step) };
        if let (Err(_), Some(fd)) = (&r, &self.report) {
            let code = step as u8;
            // SAFETY: a one-byte write from a local; the result does not
            // matter, the errno is reported either way.
            unsafe { libc::write(fd.as_raw_fd(), (&raw const code).cast(), 1) };
        }
        r
    }

    /// The steps; `step` is set before each one that can fail.
    unsafe fn run(&self, step: &mut Step) -> io::Result<()> {
        unsafe {
            *step = Step::JoinCgroup;
            if let Some(fd) = self.cgroup_procs_fd {
                let r = libc::write(fd, b"0".as_ptr().cast(), 1);
                if r < 0 {
                    return Err(io::Error::last_os_error());
                }
            }

            let mut flags = self.unshare_flags;
            if self.pid_namespace {
                flags |= libc::CLONE_NEWPID;
            }
            if flags != 0 {
                *step = Step::Unshare;
                check(libc::unshare(flags))?;
            }

            if self.pid_namespace {
                *step = Step::ForkPidNamespace;
                let pid = libc::fork();
                if pid < 0 {
                    return Err(io::Error::last_os_error());
                }
                if pid > 0 {
                    self.intermediate(pid);
                }
            }

            if let Some(m) = &self.mount {
                Self::mounts(m, step)?;
            }
            if let Some(cwd) = &self.cwd {
                *step = Step::Chdir;
                check(libc::chdir(cwd.as_ptr()))?;
            }
            if let Some(h) = &self.hostname {
                *step = Step::SetHostname;
                check(libc::sethostname(h.as_ptr(), h.as_bytes().len()))?;
            }
            if let Some((uid, gid)) = self.ids {
                drop_ids(uid, gid, step)?;
            }
            for (resource, value) in &self.rlimits {
                // Only lowering is allowed here (the ids are dropped already),
                // so a limit above the inherited hard limit becomes that.
                let mut cur = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: libc::RLIM_INFINITY,
                };
                *step = Step::GetRlimit;
                check(libc::getrlimit(*resource as _, &mut cur))?;
                let value = (*value).min(cur.rlim_max);
                let lim = libc::rlimit {
                    rlim_cur: value,
                    rlim_max: value,
                };
                *step = Step::SetRlimit;
                check(libc::setrlimit(*resource as _, &lim))?;
            }
            if self.no_new_privs {
                *step = Step::NoNewPrivs;
                check(libc::prctl(
                    libc::PR_SET_NO_NEW_PRIVS,
                    1 as c_ulong,
                    0 as c_ulong,
                    0 as c_ulong,
                    0 as c_ulong,
                ))?;
            }
            if let Some(filter) = &self.seccomp {
                let prog = sock_fprog {
                    len: filter.len() as u16,
                    filter: filter.as_ptr() as *mut sock_filter,
                };
                *step = Step::Seccomp;
                check(libc::prctl(
                    libc::PR_SET_SECCOMP,
                    2 as c_ulong, /* SECCOMP_MODE_FILTER */
                    &prog as *const sock_fprog as c_ulong,
                    0 as c_ulong,
                    0 as c_ulong,
                ))?;
            }
            Ok(())
        }
    }

    /// The process between us and the namespace's pid 1: it only waits.
    unsafe fn intermediate(&self, child: libc::pid_t) -> ! {
        unsafe {
            if let Some((uid, gid)) = self.ids {
                if drop_ids(uid, gid, &mut Step::SetUid).is_err() {
                    libc::kill(child, libc::SIGKILL);
                    libc::_exit(126);
                }
            }
            // Holding the parent's exec-status pipe open would make it
            // wait for the whole lifetime of the worker.
            if libc::syscall(libc::SYS_close_range, 0u32, u32::MAX, 0u32) < 0 {
                for fd in 0..1024 {
                    libc::close(fd);
                }
            }
            let mut status: c_int = 0;
            loop {
                let r = libc::waitpid(child, &mut status, 0);
                if r == child {
                    break;
                }
                if r < 0 && *libc::__errno_location() != libc::EINTR {
                    libc::_exit(1);
                }
            }
            if libc::WIFEXITED(status) {
                libc::_exit(libc::WEXITSTATUS(status));
            }
            if libc::WIFSIGNALED(status) {
                libc::_exit(128 + libc::WTERMSIG(status));
            }
            libc::_exit(1);
        }
    }

    unsafe fn mounts(m: &MountPlan, step: &mut Step) -> io::Result<()> {
        unsafe {
            let root = c"/";
            *step = Step::MakeMountsPrivate;
            check(libc::mount(
                std::ptr::null(),
                root.as_ptr(),
                std::ptr::null(),
                libc::MS_REC | libc::MS_PRIVATE,
                std::ptr::null(),
            ))?;
            *step = Step::BindWritable;
            for w in &m.writable {
                check(libc::mount(
                    w.as_ptr(),
                    w.as_ptr(),
                    std::ptr::null(),
                    libc::MS_BIND | libc::MS_REC,
                    std::ptr::null(),
                ))?;
            }
            let ro = MountAttr {
                attr_set: MOUNT_ATTR_RDONLY | MOUNT_ATTR_NOSUID,
                attr_clr: 0,
                propagation: 0,
                userns_fd: 0,
            };
            *step = Step::MakeReadOnly;
            check_l(libc::syscall(
                libc::SYS_mount_setattr,
                libc::AT_FDCWD,
                root.as_ptr(),
                AT_RECURSIVE,
                &ro as *const MountAttr,
                std::mem::size_of::<MountAttr>(),
            ))?;
            let rw = MountAttr {
                attr_set: 0,
                attr_clr: MOUNT_ATTR_RDONLY,
                propagation: 0,
                userns_fd: 0,
            };
            *step = Step::MakeWritable;
            for w in &m.writable {
                check_l(libc::syscall(
                    libc::SYS_mount_setattr,
                    libc::AT_FDCWD,
                    w.as_ptr(),
                    AT_RECURSIVE,
                    &rw as *const MountAttr,
                    std::mem::size_of::<MountAttr>(),
                ))?;
            }
            if m.mount_proc {
                *step = Step::MountProc;
                let proc_ = c"/proc";
                check(libc::mount(
                    c"proc".as_ptr(),
                    proc_.as_ptr(),
                    c"proc".as_ptr(),
                    libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
                    std::ptr::null(),
                ))?;
            }
            Ok(())
        }
    }
}

unsafe fn drop_ids(uid: libc::uid_t, gid: libc::gid_t, step: &mut Step) -> io::Result<()> {
    unsafe {
        *step = Step::SetGroups;
        check(libc::setgroups(0, std::ptr::null()))?;
        *step = Step::SetGid;
        check(libc::setresgid(gid, gid, gid))?;
        *step = Step::SetUid;
        check(libc::setresuid(uid, uid, uid))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_codes_round_trip() {
        for s in Step::ALL {
            assert_eq!(Step::from_code(s as u8), Some(s));
        }
        assert_eq!(Step::from_code(0), None);
        assert_eq!(Step::from_code(Step::ALL.len() as u8 + 1), None);
    }

    #[test]
    fn a_reported_step_is_read_back_once() {
        let pipe = ReportPipe::new().unwrap();
        assert_eq!(read_failed_step(&pipe.read), None);
        let code = Step::SetHostname as u8;
        // SAFETY: a one-byte write from a local.
        unsafe { libc::write(pipe.write.as_raw_fd(), (&raw const code).cast(), 1) };
        assert_eq!(read_failed_step(&pipe.read), Some(Step::SetHostname));
        assert_eq!(read_failed_step(&pipe.read), None);
    }

    /// The real path: a child whose `sethostname` fails (no privileges, no
    /// UTS namespace) reports that step. Skipped when running as root.
    #[test]
    fn a_failing_child_reports_its_step() {
        use std::os::unix::process::CommandExt;
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let pipe = ReportPipe::new().unwrap();
        let plan = std::sync::Arc::new(ChildPlan {
            hostname: Some(CString::new("maxima").unwrap()),
            report: Some(pipe.write),
            ..ChildPlan::default()
        });
        let mut cmd = std::process::Command::new("/bin/true");
        // SAFETY: apply only makes system calls on prepared data.
        unsafe {
            cmd.pre_exec(move || plan.apply());
        }
        let e = cmd
            .status()
            .expect_err("sethostname must fail unprivileged");
        assert_eq!(e.raw_os_error(), Some(libc::EPERM));
        assert_eq!(read_failed_step(&pipe.read), Some(Step::SetHostname));
    }
}
