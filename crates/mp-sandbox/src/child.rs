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

use libc::{c_int, c_ulong, rlim_t, sock_filter, sock_fprog};
use std::ffi::CString;
use std::io;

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
        unsafe {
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
                check(libc::unshare(flags))?;
            }

            if self.pid_namespace {
                let pid = libc::fork();
                if pid < 0 {
                    return Err(io::Error::last_os_error());
                }
                if pid > 0 {
                    self.intermediate(pid);
                }
            }

            if let Some(m) = &self.mount {
                Self::mounts(m)?;
            }
            if let Some(cwd) = &self.cwd {
                check(libc::chdir(cwd.as_ptr()))?;
            }
            if let Some(h) = &self.hostname {
                check(libc::sethostname(h.as_ptr(), h.as_bytes().len()))?;
            }
            if let Some((uid, gid)) = self.ids {
                drop_ids(uid, gid)?;
            }
            for (resource, value) in &self.rlimits {
                // Only lowering is allowed here (the ids are dropped already),
                // so a limit above the inherited hard limit becomes that.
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
            if self.no_new_privs {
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
                if drop_ids(uid, gid).is_err() {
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

    unsafe fn mounts(m: &MountPlan) -> io::Result<()> {
        unsafe {
            let root = c"/";
            check(libc::mount(
                std::ptr::null(),
                root.as_ptr(),
                std::ptr::null(),
                libc::MS_REC | libc::MS_PRIVATE,
                std::ptr::null(),
            ))?;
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

unsafe fn drop_ids(uid: libc::uid_t, gid: libc::gid_t) -> io::Result<()> {
    unsafe {
        check(libc::setgroups(0, std::ptr::null()))?;
        check(libc::setresgid(gid, gid, gid))?;
        check(libc::setresuid(uid, uid, uid))?;
    }
    Ok(())
}
