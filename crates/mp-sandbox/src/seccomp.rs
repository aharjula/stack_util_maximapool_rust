// SPDX-License-Identifier: GPL-3.0-or-later
//! The seccomp filter: system calls a Maxima process has no use for.
//!
//! It is a deny-list. Maxima, the Lisps it runs on and gnuplot use a wide and
//! version-dependent set of system calls, so the filter blocks the calls that
//! would widen the kernel attack surface or escape the other layers, rather
//! than listing the allowed ones:
//!
//! * tracing and reading other processes (`ptrace`, `process_vm_readv`,
//!   `process_vm_writev`);
//! * mounting, in both the old and the new mount API, `unshare`, `setns`, and
//!   `clone` with namespace flags;
//! * creating sockets (`socket`): the workers of one fork spawner mother
//!   share an empty network namespace, and with it the abstract Unix socket
//!   namespace (see `Isolation::fork_mother_namespaces`). Maxima on SBCL,
//!   GCL and CLISP, and gnuplot, do not need sockets (measured with every
//!   combination, plots included; CLISP's user lookup asks nscd through one
//!   and falls back to the files). `socketpair` stays allowed: its sockets
//!   have no address, and GCL 5.49 uses it;
//! * `bpf`, kernel keyrings, `kexec`, kernel modules, `perf_event_open`,
//!   `userfaultfd`, file handles, swap, `reboot`, `acct`, `quotactl`,
//!   `syslog`, `fanotify`, `io_uring`, `vhangup`;
//! * on x86-64 also `iopl`, `ioperm`, `modify_ldt`, `uselib` and the x32
//!   ABI.
//!
//! Denied calls fail with `EPERM` instead of killing the process, so Maxima
//! reports an error rather than vanishing. `clone3` fails with `ENOSYS`,
//! because its flags are in memory the filter cannot inspect; libc then falls
//! back to `clone`, whose flags it can. `execve` stays allowed (STACK runs
//! gnuplot for plots), and so does `personality` (GCL re-executes itself with
//! address-space randomisation turned off). A process of a foreign
//! architecture is killed. The filter requires `no_new_privs`, which is set
//! just before it.

use libc::sock_filter;

#[cfg(target_arch = "x86_64")]
const AUDIT_ARCH: u32 = 0xC000_003E;
#[cfg(target_arch = "aarch64")]
const AUDIT_ARCH: u32 = 0xC000_00B7;

const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;
const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;

const BPF_LD_W_ABS: u16 = 0x20;
const BPF_JEQ_K: u16 = 0x15;
const BPF_JGE_K: u16 = 0x35;
const BPF_JSET_K: u16 = 0x45;
const BPF_RET_K: u16 = 0x06;

const OFFSET_NR: u32 = 0;
const OFFSET_ARCH: u32 = 4;
/// Low 32 bits of the first argument (little-endian).
const OFFSET_ARG0_LO: u32 = 16;

const CLONE_NAMESPACE_FLAGS: u32 = (libc::CLONE_NEWNS
    | libc::CLONE_NEWCGROUP
    | libc::CLONE_NEWUTS
    | libc::CLONE_NEWIPC
    | libc::CLONE_NEWUSER
    | libc::CLONE_NEWPID
    | libc::CLONE_NEWNET
    | 0x80/* CLONE_NEWTIME */) as u32;

/// System calls a Maxima process has no business making.
pub fn denied_syscalls() -> Vec<(&'static str, libc::c_long)> {
    #[allow(unused_mut)]
    let mut v = vec![
        ("ptrace", libc::SYS_ptrace),
        ("socket", libc::SYS_socket),
        ("process_vm_readv", libc::SYS_process_vm_readv),
        ("process_vm_writev", libc::SYS_process_vm_writev),
        ("mount", libc::SYS_mount),
        ("umount2", libc::SYS_umount2),
        ("pivot_root", libc::SYS_pivot_root),
        ("chroot", libc::SYS_chroot),
        ("unshare", libc::SYS_unshare),
        ("setns", libc::SYS_setns),
        ("bpf", libc::SYS_bpf),
        ("keyctl", libc::SYS_keyctl),
        ("add_key", libc::SYS_add_key),
        ("request_key", libc::SYS_request_key),
        ("kexec_load", libc::SYS_kexec_load),
        ("kexec_file_load", libc::SYS_kexec_file_load),
        ("init_module", libc::SYS_init_module),
        ("finit_module", libc::SYS_finit_module),
        ("delete_module", libc::SYS_delete_module),
        ("perf_event_open", libc::SYS_perf_event_open),
        ("userfaultfd", libc::SYS_userfaultfd),
        ("open_by_handle_at", libc::SYS_open_by_handle_at),
        ("name_to_handle_at", libc::SYS_name_to_handle_at),
        ("swapon", libc::SYS_swapon),
        ("swapoff", libc::SYS_swapoff),
        ("reboot", libc::SYS_reboot),
        ("acct", libc::SYS_acct),
        ("quotactl", libc::SYS_quotactl),
        ("syslog", libc::SYS_syslog),
        ("fanotify_init", libc::SYS_fanotify_init),
        ("fsopen", libc::SYS_fsopen),
        ("fsmount", libc::SYS_fsmount),
        ("fsconfig", libc::SYS_fsconfig),
        ("fspick", libc::SYS_fspick),
        ("open_tree", libc::SYS_open_tree),
        ("move_mount", libc::SYS_move_mount),
        ("mount_setattr", libc::SYS_mount_setattr),
        ("io_uring_setup", libc::SYS_io_uring_setup),
        ("vhangup", libc::SYS_vhangup),
    ];
    #[cfg(target_arch = "x86_64")]
    v.extend([
        ("iopl", libc::SYS_iopl),
        ("ioperm", libc::SYS_ioperm),
        ("modify_ldt", libc::SYS_modify_ldt),
        ("uselib", libc::SYS_uselib),
    ]);
    v
}

enum Target {
    Allow,
    Deny,
    NoSys,
    Kill,
}

enum Insn {
    Load(u32),
    /// Jump to `Target` if equal, else fall through.
    JeqTo(u32, Target),
    /// If equal fall through, else jump to `Target`.
    JneTo(u32, Target),
    JgeTo(u32, Target),
    JsetTo(u32, Target),
    Ret(Target),
}

/// The BPF program. Terminal instructions sit at the end and all jumps go
/// forward to them, as BPF requires.
pub fn filter() -> Vec<sock_filter> {
    use Insn::*;
    let mut prog = vec![
        Load(OFFSET_ARCH),
        JneTo(AUDIT_ARCH, Target::Kill),
        Load(OFFSET_NR),
    ];
    #[cfg(target_arch = "x86_64")]
    prog.push(JgeTo(0x4000_0000, Target::Deny)); // x32 ABI
    for (_, nr) in denied_syscalls() {
        prog.push(JeqTo(nr as u32, Target::Deny));
    }
    prog.push(JeqTo(libc::SYS_clone3 as u32, Target::NoSys));
    prog.push(JneTo(libc::SYS_clone as u32, Target::Allow));
    prog.push(Load(OFFSET_ARG0_LO));
    prog.push(JsetTo(CLONE_NAMESPACE_FLAGS, Target::Deny));
    prog.push(Ret(Target::Allow));

    // Terminals after the body.
    let body = prog.len();
    let pos = |t: &Target| -> usize {
        body + match t {
            Target::Allow => 0,
            Target::Deny => 1,
            Target::NoSys => 2,
            Target::Kill => 3,
        }
    };
    let mut out = Vec::with_capacity(body + 4);
    for (i, insn) in prog.iter().enumerate() {
        let off = |t: &Target| -> u8 {
            let d = pos(t) - i - 1;
            u8::try_from(d).expect("seccomp jump too long")
        };
        out.push(match insn {
            Load(o) => stmt(BPF_LD_W_ABS, *o),
            JeqTo(k, t) => jump(BPF_JEQ_K, *k, off(t), 0),
            JneTo(k, t) => jump(BPF_JEQ_K, *k, 0, off(t)),
            JgeTo(k, t) => jump(BPF_JGE_K, *k, off(t), 0),
            JsetTo(k, t) => jump(BPF_JSET_K, *k, off(t), 0),
            Ret(t) => stmt(BPF_RET_K, ret_value(t)),
        });
    }
    for t in [Target::Allow, Target::Deny, Target::NoSys, Target::Kill] {
        out.push(stmt(BPF_RET_K, ret_value(&t)));
    }
    out
}

fn ret_value(t: &Target) -> u32 {
    match t {
        Target::Allow => SECCOMP_RET_ALLOW,
        Target::Deny => SECCOMP_RET_ERRNO | libc::EPERM as u32,
        Target::NoSys => SECCOMP_RET_ERRNO | libc::ENOSYS as u32,
        Target::Kill => SECCOMP_RET_KILL_PROCESS,
    }
}

fn stmt(code: u16, k: u32) -> sock_filter {
    sock_filter {
        code,
        jt: 0,
        jf: 0,
        k,
    }
}

fn jump(code: u16, k: u32, jt: u8, jf: u8) -> sock_filter {
    sock_filter { code, jt, jf, k }
}

/// Whether the kernel supports seccomp filters at all.
pub fn kernel_supports_seccomp() -> bool {
    std::fs::read_to_string("/proc/self/status")
        .is_ok_and(|s| s.lines().any(|l| l.starts_with("Seccomp:")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tiny BPF interpreter, enough to check the program's decisions.
    fn run(prog: &[sock_filter], arch: u32, nr: u32, arg0: u32) -> u32 {
        let mut acc = 0u32;
        let mut pc = 0usize;
        loop {
            let i = &prog[pc];
            match i.code {
                BPF_LD_W_ABS => {
                    acc = match i.k {
                        OFFSET_NR => nr,
                        OFFSET_ARCH => arch,
                        OFFSET_ARG0_LO => arg0,
                        _ => panic!("unexpected load"),
                    }
                }
                BPF_JEQ_K | BPF_JGE_K | BPF_JSET_K => {
                    let hit = match i.code {
                        BPF_JEQ_K => acc == i.k,
                        BPF_JGE_K => acc >= i.k,
                        _ => acc & i.k != 0,
                    };
                    pc += if hit { i.jt as usize } else { i.jf as usize };
                }
                BPF_RET_K => return i.k,
                c => panic!("unknown opcode {c}"),
            }
            pc += 1;
        }
    }

    #[test]
    fn decisions() {
        let p = filter();
        let deny = SECCOMP_RET_ERRNO | libc::EPERM as u32;
        assert_eq!(
            run(&p, AUDIT_ARCH, libc::SYS_read as u32, 0),
            SECCOMP_RET_ALLOW
        );
        assert_eq!(
            run(&p, AUDIT_ARCH, libc::SYS_execve as u32, 0),
            SECCOMP_RET_ALLOW
        );
        assert_eq!(
            run(&p, AUDIT_ARCH, libc::SYS_personality as u32, 0),
            SECCOMP_RET_ALLOW
        );
        assert_eq!(run(&p, AUDIT_ARCH, libc::SYS_ptrace as u32, 0), deny);
        assert_eq!(run(&p, AUDIT_ARCH, libc::SYS_mount as u32, 0), deny);
        assert_eq!(run(&p, AUDIT_ARCH, libc::SYS_unshare as u32, 0), deny);
        assert_eq!(run(&p, AUDIT_ARCH, libc::SYS_socket as u32, 0), deny);
        assert_eq!(
            run(&p, AUDIT_ARCH, libc::SYS_socketpair as u32, 0),
            SECCOMP_RET_ALLOW
        );
        assert_eq!(
            run(&p, AUDIT_ARCH, libc::SYS_clone3 as u32, 0),
            SECCOMP_RET_ERRNO | libc::ENOSYS as u32
        );
        // Plain fork/thread creation is fine, namespaces are not.
        let thread_flags = (libc::CLONE_VM | libc::CLONE_THREAD | libc::CLONE_SIGHAND) as u32;
        assert_eq!(
            run(&p, AUDIT_ARCH, libc::SYS_clone as u32, thread_flags),
            SECCOMP_RET_ALLOW
        );
        assert_eq!(
            run(
                &p,
                AUDIT_ARCH,
                libc::SYS_clone as u32,
                libc::CLONE_NEWNET as u32
            ),
            deny
        );
        assert_eq!(
            run(
                &p,
                AUDIT_ARCH,
                libc::SYS_clone as u32,
                libc::CLONE_NEWUSER as u32
            ),
            deny
        );
        // Foreign architecture.
        assert_eq!(
            run(&p, 0x4000_0003, libc::SYS_read as u32, 0),
            SECCOMP_RET_KILL_PROCESS
        );
        #[cfg(target_arch = "x86_64")]
        assert_eq!(run(&p, AUDIT_ARCH, 0x4000_0000 | 1, 0), deny);
    }
}
