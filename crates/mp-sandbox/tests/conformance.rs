// SPDX-License-Identifier: GPL-3.0-or-later
//! Runs the conformance checks with whatever this environment allows.
//!
//! * Unprivileged: seccomp, no_new_privs and rlimits; cgroups too when the
//!   test binary runs alone in a delegated cgroup, e.g.
//!   `systemd-run --user --scope -p Delegate=yes <test binary> unprivileged_layers`
//!   (`cargo test -p mp-sandbox --test conformance --no-run` prints its path).
//! * As root: every layer, with the default configuration.

use mp_config::GlobalConfig;
use mp_sandbox::conformance::{self, Outcome};
use mp_sandbox::{Sandbox, SandboxSettings};
use std::os::unix::fs::PermissionsExt;

fn scratch() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    // Worker uids must be able to traverse to their directories.
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    d
}

fn assert_no_failures(report: &conformance::Report) {
    for c in &report.checks {
        eprintln!("{:<24} {:?}", c.name, c.outcome);
    }
    assert!(report.failures().is_empty(), "{:?}", report.failures());
    assert!(matches!(report.checks[0].outcome, Outcome::Pass));
}

#[tokio::test(flavor = "multi_thread")]
async fn unprivileged_layers() {
    let mut cfg = GlobalConfig::default();
    let iso = &mut cfg.isolation;
    iso.separate_uids = false;
    iso.mount_namespace = false;
    iso.pid_namespace = false;
    iso.ipc_namespace = false;
    iso.uts_namespace = false;
    iso.net_namespace = false;
    let sandbox = Sandbox::new(SandboxSettings::from_config(&cfg))
        .expect("unprivileged layers are always possible");
    assert!(sandbox.active().seccomp && sandbox.active().rlimits);
    let d = scratch();
    sandbox.self_test(d.path()).await.unwrap();
    let report = conformance::run(&sandbox, d.path()).await;
    assert_no_failures(&report);
    for name in [
        "seccomp",
        "no_new_privs",
        "rlimits",
        "rlimit_fsize_enforced",
    ] {
        let c = report.checks.iter().find(|c| c.name == name).unwrap();
        assert_eq!(c.outcome, Outcome::Pass, "{name}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn all_layers_when_privileged() {
    let cfg = GlobalConfig::default();
    let sandbox = match Sandbox::new(SandboxSettings::from_config(&cfg)) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("skipped, not privileged: {e}");
            return;
        }
    };
    let d = scratch();
    sandbox.self_test(d.path()).await.unwrap();
    assert_no_failures(&conformance::run(&sandbox, d.path()).await);
}

#[test]
fn missing_privileges_are_explained() {
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let err = Sandbox::new(SandboxSettings::from_config(&GlobalConfig::default()))
        .err()
        .expect("defaults need privileges");
    let text = err.to_string();
    assert!(
        text.contains("isolation.separate_uids") && text.contains("CAP_SYS_ADMIN"),
        "{text}"
    );
}
