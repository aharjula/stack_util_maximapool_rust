// SPDX-License-Identifier: GPL-3.0-or-later
//! The sandbox as an ordered list of system calls, and running that list in
//! the child between `fork` and `exec`.
//!
//! [`ChildPlan`] holds everything prepared in the parent: the cgroup's
//! `cgroup.procs` descriptor, the namespaces to create, the mounts, the
//! hostname, the working directory, the ids, the resource limits, and the
//! compiled seccomp filter. [`ChildPlan::ops`] turns it into a list of
//! operations in the order the layers must be applied:
//!
//! join the cgroup, unshare the namespaces, fork for the pid namespace, make
//! mounts private, bind the writable directories, make `/` read-only and the
//! writable directories writable again, mount `/proc`, set the hostname,
//! drop supplementary groups, gid and uid, enter the working directory (as
//! the worker, since its directory is private to its uid), set the resource
//! limits, set `no_new_privs`, install the seccomp filter.
//!
//! The list has two executors. The exec path runs it here, in the
//! `pre_exec` hook of the command. That code runs in the child of a
//! multi-threaded process, where only async-signal-safe operations are
//! allowed, so it only makes system calls on data prepared beforehand: no
//! allocation, no locks. The fork path renders the same list as an
//! s-expression, which the SBCL mother's forked child executes with its own
//! system-call bindings. One list keeps the order and the content of the
//! sandbox in one place, and the Lisp side makes no decisions of its own.
//!
//! Each operation carries a [`Step`] code. `pre_exec` can only hand an errno
//! back to the parent, so before a failing step returns, the child writes the
//! step's code to the plan's report pipe (close-on-exec, so it disappears
//! when the exec succeeds). The forked child writes the code and the errno.
//! The parent reads it to say which step failed.

use libc::{c_int, c_ulong, rlim_t, sock_filter, sock_fprog};
use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};

/// The steps of [`Ops::apply`] (and of the fork spawner's child) that can
/// fail, as written to the report pipe.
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
    /// Fork spawner only: the child must be a single thread for the plan.
    SingleThread,
}

impl Step {
    const ALL: [Step; 18] = [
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
        Step::SingleThread,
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
            Step::SingleThread => "making the forked child a single thread for its sandbox",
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

/// The step a failed child reported, if any, with the errno if it sent one.
/// An exec child writes the step's code before it hands its errno to the
/// parent, so once `spawn` has failed, the code is already in the pipe. A
/// fork spawner's child has no other way to report the errno, so it sends
/// it as a second byte.
pub(crate) fn read_failure(read: &OwnedFd) -> Option<(Step, Option<i32>)> {
    let mut b = [0u8; 2];
    // SAFETY: a read of at most two bytes into a local.
    let n = unsafe { libc::read(read.as_raw_fd(), b.as_mut_ptr().cast(), 2) };
    let step = Step::from_code(b[0]).filter(|_| n >= 1)?;
    Some((step, (n == 2 && b[1] != 0).then_some(i32::from(b[1]))))
}

#[cfg(test)]
fn read_failed_step(read: &OwnedFd) -> Option<Step> {
    read_failure(read).map(|(s, _)| s)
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
}

#[derive(Debug)]
pub(crate) struct MountPlan {
    pub writable: Vec<CString>,
    pub mount_proc: bool,
}

/// One system call (or, for the pid namespace, one fork) of the plan. The
/// list is the single description of what a sandboxed child does: the exec
/// path runs it in Rust ([`Ops::apply`]), the fork path renders it for the
/// SBCL mother ([`Ops::to_lisp`]).
#[derive(Debug, Clone)]
pub(crate) enum Op {
    /// Write "0" to this descriptor (`cgroup.procs`).
    JoinCgroup(c_int),
    Unshare(c_int),
    /// Fork; the parent becomes the intermediate process that drops to
    /// these ids, closes everything and relays the child's exit status.
    ForkPidNamespace(Option<(libc::uid_t, libc::gid_t)>),
    Mount {
        step: Step,
        source: Option<CString>,
        target: CString,
        fstype: Option<CString>,
        flags: c_ulong,
    },
    /// `mount_setattr(path, AT_RECURSIVE)`.
    SetAttr {
        step: Step,
        path: CString,
        set: u64,
        clear: u64,
    },
    Chdir(CString),
    SetHostname(CString),
    SetGroups,
    SetGid(libc::gid_t),
    SetUid(libc::uid_t),
    /// Lower a limit to this value, or to the current hard limit if that is
    /// lower (the ids are dropped already).
    Rlimit(c_int, rlim_t),
    NoNewPrivs,
    Seccomp(Vec<sock_filter>),
}

impl Op {
    pub(crate) fn step(&self) -> Step {
        match self {
            Op::JoinCgroup(_) => Step::JoinCgroup,
            Op::Unshare(_) => Step::Unshare,
            Op::ForkPidNamespace(_) => Step::ForkPidNamespace,
            Op::Mount { step, .. } | Op::SetAttr { step, .. } => *step,
            Op::Chdir(_) => Step::Chdir,
            Op::SetHostname(_) => Step::SetHostname,
            Op::SetGroups => Step::SetGroups,
            Op::SetGid(_) => Step::SetGid,
            Op::SetUid(_) => Step::SetUid,
            Op::Rlimit(..) => Step::SetRlimit,
            Op::NoNewPrivs => Step::NoNewPrivs,
            Op::Seccomp(_) => Step::Seccomp,
        }
    }
}

impl ChildPlan {
    /// The operations, in the order they must run:
    ///
    /// 1. join the worker cgroup (before anything can fork),
    /// 2. `unshare` the namespaces,
    /// 3. with a pid namespace: fork once more; the intermediate process
    ///    drops its privileges, closes all descriptors and waits, relaying
    ///    the exit status, while the grandchild (pid 1 of the namespace)
    ///    carries on,
    /// 4. mounts: everything read-only and nosuid, except the writable
    ///    directories; a fresh `/proc` for the pid namespace; `chdir` again
    ///    so the working directory refers to the new mounts,
    /// 5. hostname,
    /// 6. drop to the worker uid/gid,
    /// 7. rlimits, `no_new_privs`, and finally seccomp (which forbids several
    ///    of the calls above).
    pub(crate) fn ops(&self) -> Vec<Op> {
        let mut ops = Vec::new();
        if let Some(fd) = self.cgroup_procs_fd {
            ops.push(Op::JoinCgroup(fd));
        }
        let mut flags = self.unshare_flags;
        if self.pid_namespace {
            flags |= libc::CLONE_NEWPID;
        }
        if flags != 0 {
            ops.push(Op::Unshare(flags));
        }
        if self.pid_namespace {
            ops.push(Op::ForkPidNamespace(self.ids));
        }
        if let Some(m) = &self.mount {
            ops.push(Op::Mount {
                step: Step::MakeMountsPrivate,
                source: None,
                target: CString::from(c"/"),
                fstype: None,
                flags: libc::MS_REC | libc::MS_PRIVATE,
            });
            for w in &m.writable {
                ops.push(Op::Mount {
                    step: Step::BindWritable,
                    source: Some(w.clone()),
                    target: w.clone(),
                    fstype: None,
                    flags: libc::MS_BIND | libc::MS_REC,
                });
            }
            ops.push(Op::SetAttr {
                step: Step::MakeReadOnly,
                path: CString::from(c"/"),
                set: MOUNT_ATTR_RDONLY | MOUNT_ATTR_NOSUID,
                clear: 0,
            });
            for w in &m.writable {
                ops.push(Op::SetAttr {
                    step: Step::MakeWritable,
                    path: w.clone(),
                    set: 0,
                    clear: MOUNT_ATTR_RDONLY,
                });
            }
            if m.mount_proc {
                ops.push(Op::Mount {
                    step: Step::MountProc,
                    source: Some(CString::from(c"proc")),
                    target: CString::from(c"/proc"),
                    fstype: Some(CString::from(c"proc")),
                    flags: libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
                });
            }
        }
        if let Some(h) = &self.hostname {
            ops.push(Op::SetHostname(h.clone()));
        }
        if let Some((uid, gid)) = self.ids {
            ops.extend([Op::SetGroups, Op::SetGid(gid), Op::SetUid(uid)]);
        }
        // As the worker: its directory is private to its uid (mode 0700).
        if let Some(cwd) = &self.cwd {
            ops.push(Op::Chdir(cwd.clone()));
        }
        for &(resource, value) in &self.rlimits {
            ops.push(Op::Rlimit(resource, value));
        }
        if self.no_new_privs {
            ops.push(Op::NoNewPrivs);
        }
        if let Some(f) = &self.seccomp {
            ops.push(Op::Seccomp(f.clone()));
        }
        ops
    }
}

/// A prepared operation list, ready to run in a forked child.
#[derive(Debug)]
pub(crate) struct Ops {
    pub ops: Vec<Op>,
    /// Write end of the report pipe.
    pub report: Option<OwnedFd>,
}

impl Ops {
    /// # Safety
    /// Must only be called in a freshly forked child, before `exec`.
    pub(crate) unsafe fn apply(&self) -> io::Result<()> {
        for op in &self.ops {
            // SAFETY: as for this function.
            if let Err(e) = unsafe { run(op) } {
                if let Some(fd) = &self.report {
                    let code = op.step() as u8;
                    // SAFETY: a one-byte write from a local; the result does
                    // not matter, the errno is reported either way.
                    unsafe { libc::write(fd.as_raw_fd(), (&raw const code).cast(), 1) };
                }
                return Err(e);
            }
        }
        Ok(())
    }

    /// The list as an s-expression for the SBCL mother: one
    /// `(step-code :operation arguments...)` per operation. Descriptors are
    /// replaced by their index in the message's descriptor array, as
    /// `fd_index` gives it.
    pub(crate) fn to_lisp(&self, fd_index: impl Fn(c_int) -> Option<usize>) -> io::Result<String> {
        use std::fmt::Write;
        let str_ = |c: &CString| -> io::Result<String> {
            let s = c.to_str().map_err(|_| {
                io::Error::other(format!(
                    "{c:?} is not valid UTF-8, the mother cannot be given it"
                ))
            })?;
            Ok(format!(
                "\"{}\"",
                s.replace('\\', "\\\\").replace('"', "\\\"")
            ))
        };
        let opt = |c: &Option<CString>| -> io::Result<String> {
            c.as_ref().map(str_).unwrap_or(Ok("nil".into()))
        };
        let mut out = String::from("(");
        for op in &self.ops {
            let code = op.step() as u8;
            let body = match op {
                Op::JoinCgroup(fd) => {
                    let i = fd_index(*fd)
                        .ok_or_else(|| io::Error::other("the cgroup descriptor is not passed"))?;
                    format!(":join-cgroup {i}")
                }
                Op::Unshare(f) => format!(":unshare {f}"),
                Op::ForkPidNamespace(Some((u, g))) => format!(":fork-pid-namespace {u} {g}"),
                Op::ForkPidNamespace(None) => ":fork-pid-namespace nil nil".into(),
                Op::Mount {
                    source,
                    target,
                    fstype,
                    flags,
                    ..
                } => format!(
                    ":mount {} {} {} {flags}",
                    opt(source)?,
                    str_(target)?,
                    opt(fstype)?
                ),
                Op::SetAttr {
                    path, set, clear, ..
                } => {
                    format!(":setattr {} {set} {clear}", str_(path)?)
                }
                Op::Chdir(p) => format!(":chdir {}", str_(p)?),
                Op::SetHostname(h) => format!(":sethostname {}", str_(h)?),
                Op::SetGroups => ":setgroups".into(),
                Op::SetGid(g) => format!(":setresgid {g}"),
                Op::SetUid(u) => format!(":setresuid {u}"),
                Op::Rlimit(r, v) => format!(":rlimit {r} {v}"),
                Op::NoNewPrivs => ":no-new-privs".into(),
                Op::Seccomp(filter) => {
                    let mut v = String::from(":seccomp #(");
                    for f in filter {
                        let _ = write!(v, "{} {} {} {} ", f.code, f.jt, f.jf, f.k);
                    }
                    v.push(')');
                    v
                }
            };
            let _ = write!(out, "({code} {body}) ");
        }
        out.push(')');
        Ok(out)
    }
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

/// Runs one operation.
///
/// # Safety
/// Must only be called in a freshly forked child, before `exec`.
unsafe fn run(op: &Op) -> io::Result<()> {
    unsafe {
        match op {
            Op::JoinCgroup(fd) => {
                if libc::write(*fd, b"0".as_ptr().cast(), 1) < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Op::Unshare(flags) => check(libc::unshare(*flags))?,
            Op::ForkPidNamespace(ids) => {
                let pid = libc::fork();
                if pid < 0 {
                    return Err(io::Error::last_os_error());
                }
                if pid > 0 {
                    intermediate(pid, *ids);
                }
            }
            Op::Mount {
                source,
                target,
                fstype,
                flags,
                ..
            } => check(libc::mount(
                source.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
                target.as_ptr(),
                fstype.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
                *flags,
                std::ptr::null(),
            ))?,
            Op::SetAttr {
                path, set, clear, ..
            } => {
                let attr = MountAttr {
                    attr_set: *set,
                    attr_clr: *clear,
                    propagation: 0,
                    userns_fd: 0,
                };
                check_l(libc::syscall(
                    libc::SYS_mount_setattr,
                    libc::AT_FDCWD,
                    path.as_ptr(),
                    AT_RECURSIVE,
                    &attr as *const MountAttr,
                    std::mem::size_of::<MountAttr>(),
                ))?
            }
            Op::Chdir(p) => check(libc::chdir(p.as_ptr()))?,
            Op::SetHostname(h) => check(libc::sethostname(h.as_ptr(), h.as_bytes().len()))?,
            Op::SetGroups => check(libc::setgroups(0, std::ptr::null()))?,
            Op::SetGid(g) => check(libc::setresgid(*g, *g, *g))?,
            Op::SetUid(u) => check(libc::setresuid(*u, *u, *u))?,
            Op::Rlimit(resource, value) => {
                let mut cur = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: libc::RLIM_INFINITY,
                };
                check(libc::getrlimit(*resource as _, &mut cur))?;
                let value = (*value).min(cur.rlim_max);
                let lim = libc::rlimit {
                    rlim_cur: value,
                    rlim_max: value,
                };
                check(libc::setrlimit(*resource as _, &lim))?;
            }
            Op::NoNewPrivs => check(libc::prctl(
                libc::PR_SET_NO_NEW_PRIVS,
                1 as c_ulong,
                0 as c_ulong,
                0 as c_ulong,
                0 as c_ulong,
            ))?,
            Op::Seccomp(filter) => {
                let prog = sock_fprog {
                    len: filter.len() as u16,
                    filter: filter.as_ptr() as *mut sock_filter,
                };
                check(libc::prctl(
                    libc::PR_SET_SECCOMP,
                    2 as c_ulong, /* SECCOMP_MODE_FILTER */
                    &prog as *const sock_fprog as c_ulong,
                    0 as c_ulong,
                    0 as c_ulong,
                ))?
            }
        }
    }
    Ok(())
}

/// The process between us and the namespace's pid 1: it only waits.
unsafe fn intermediate(child: libc::pid_t, ids: Option<(libc::uid_t, libc::gid_t)>) -> ! {
    unsafe {
        if let Some((uid, gid)) = ids {
            let ok = libc::setgroups(0, std::ptr::null()) == 0
                && libc::setresgid(gid, gid, gid) == 0
                && libc::setresuid(uid, uid, uid) == 0;
            if !ok {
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

    fn full_plan() -> ChildPlan {
        ChildPlan {
            cgroup_procs_fd: Some(7),
            unshare_flags: libc::CLONE_NEWNS | libc::CLONE_NEWUTS,
            pid_namespace: true,
            mount: Some(MountPlan {
                writable: vec![CString::new("/w/a \"b\"").unwrap()],
                mount_proc: true,
            }),
            hostname: Some(CString::new("maxima").unwrap()),
            cwd: Some(CString::new("/w").unwrap()),
            ids: Some((1000, 1001)),
            rlimits: vec![(libc::RLIMIT_CORE as i32, 0)],
            no_new_privs: true,
            seccomp: Some(vec![sock_filter {
                code: 6,
                jt: 0,
                jf: 0,
                k: 0x7fff0000,
            }]),
        }
    }

    #[test]
    fn operations_run_in_the_documented_order() {
        let steps: Vec<Step> = full_plan().ops().iter().map(Op::step).collect();
        use Step::*;
        assert_eq!(
            steps,
            [
                JoinCgroup,
                Unshare,
                ForkPidNamespace,
                MakeMountsPrivate,
                BindWritable,
                MakeReadOnly,
                MakeWritable,
                MountProc,
                SetHostname,
                SetGroups,
                SetGid,
                SetUid,
                Chdir,
                SetRlimit,
                NoNewPrivs,
                Seccomp
            ]
        );
    }

    #[test]
    fn the_lisp_rendering_names_descriptors_by_index_and_escapes_strings() {
        let ops = Ops {
            ops: full_plan().ops(),
            report: None,
        };
        let lisp = ops.to_lisp(|fd| (fd == 7).then_some(3)).unwrap();
        assert!(lisp.starts_with("((1 :join-cgroup 3) "), "{lisp}");
        assert!(lisp.contains("(3 :fork-pid-namespace 1000 1001)"), "{lisp}");
        assert!(
            lisp.contains(r#"(5 :mount "/w/a \"b\"" "/w/a \"b\"" nil 20480)"#),
            "{lisp}"
        );
        assert!(
            lisp.contains("(17 :seccomp #(6 0 0 2147418112 )) )"),
            "{lisp}"
        );
        assert!(
            ops.to_lisp(|_| None).is_err(),
            "an unpassed descriptor is an error"
        );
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
        let plan = ChildPlan {
            hostname: Some(CString::new("maxima").unwrap()),
            ..ChildPlan::default()
        };
        let plan = std::sync::Arc::new(Ops {
            ops: plan.ops(),
            report: Some(pipe.write),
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
