// SPDX-License-Identifier: GPL-3.0-or-later
//! `maximapool sandbox-check`: shows which isolation layers are active and
//! proves each of them from inside a sandbox.
//!
//! The checks of [`mp_sandbox::conformance`] run small shell scripts confined
//! exactly like a worker and inspect what they can see and do: the user id,
//! the read-only file system, the namespaces, the seccomp filter, the
//! resource limits, the cgroup, and that killing a worker reaches all its
//! processes. Run it after installing and after changing `[isolation]`.
//!
//! With `--fork ENDPOINT`, the same checks also run through that endpoint's
//! SBCL fork spawner: its image is started as a mother process, which forks a
//! child that applies the worker sandbox and then executes the check script.
//! That proves the sandbox that forked workers get, which is set up by Lisp
//! code in the mother's child rather than by the server.
//!
//! The command needs the same privileges as the server; to check cgroups it
//! needs a delegated cgroup of its own (for example through
//! `systemd-run --scope -p Delegate=yes`).

use mp_config::GlobalConfig;
use mp_sandbox::conformance::{self, Outcome};
use mp_sandbox::{Sandbox, SandboxSettings};
use serde::Serialize;

#[derive(Serialize, Default)]
pub struct CheckSummary {
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
    pub active_layers: Vec<(&'static str, bool)>,
    pub checks: Vec<conformance::CheckResult>,
    /// The checks through the fork spawner, if asked for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fork_checks: Option<ForkChecks>,
}

#[derive(Serialize)]
pub struct ForkChecks {
    pub endpoint: String,
    pub checks: Vec<conformance::CheckResult>,
}

impl CheckSummary {
    pub fn failed(&self) -> bool {
        !self.errors.is_empty()
            || self
                .checks
                .iter()
                .chain(self.fork_checks.iter().flat_map(|f| &f.checks))
                .any(|c| matches!(c.outcome, Outcome::Fail(_)))
    }
}

pub async fn sandbox_check(cfg: &GlobalConfig, fork: Option<&str>) -> CheckSummary {
    let mut s = CheckSummary::default();
    let sandbox = match Sandbox::new(SandboxSettings::from_config(cfg)) {
        Ok(sb) => sb,
        Err(e) => {
            s.errors.push(e.to_string());
            return s;
        }
    };
    s.warnings.extend(sandbox.warnings().iter().cloned());
    s.active_layers = sandbox.active().list();

    let scratch = cfg.tmp_dir.join("sandbox-check");
    let _ = std::fs::remove_dir_all(&scratch);
    if let Err(e) = std::fs::create_dir_all(&scratch) {
        s.errors
            .push(format!("cannot create {}: {e}", scratch.display()));
        return s;
    }
    if sandbox.active().separate_uids {
        let blocked = mp_sandbox::untraversable_ancestors(&scratch);
        if !blocked.is_empty() {
            s.errors.push(format!(
                "worker uids cannot reach tmp_dir {}: no 'x' permission for others on {}",
                cfg.tmp_dir.display(),
                blocked
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
            return s;
        }
    }
    if let Err(e) = sandbox.self_test(&scratch).await {
        s.errors.push(e);
        return s;
    }
    s.checks = conformance::run(&sandbox, &scratch).await.checks;
    if let Some(endpoint) = fork {
        match fork_checks(cfg, &sandbox, endpoint, &scratch).await {
            Ok(checks) => {
                s.fork_checks = Some(ForkChecks {
                    endpoint: endpoint.to_string(),
                    checks,
                })
            }
            Err(e) => s.errors.push(e),
        }
    }
    let _ = std::fs::remove_dir_all(&scratch);
    s
}

/// The checks again, each script started by the endpoint's mother.
async fn fork_checks(
    cfg: &GlobalConfig,
    sandbox: &Sandbox,
    endpoint: &str,
    scratch: &std::path::Path,
) -> Result<Vec<conformance::CheckResult>, String> {
    let manifest = mp_maxima::image::current_manifest(&cfg.state_dir, endpoint).ok_or_else(|| {
        format!("endpoint {endpoint} has no built image; build it first: maximapool build {endpoint}")
    })?;
    if manifest.lisp != mp_config::Lisp::Sbcl {
        return Err(format!(
            "endpoint {endpoint} runs on {}; the fork spawner needs SBCL",
            manifest.lisp
        ));
    }
    let launcher = mp_pool::fork::ForkLauncher {
        mother: mp_pool::fork::Mother::new(endpoint, &manifest, &scratch.join("mother"), sandbox),
        isolation: std::sync::Arc::new(sandbox.clone()),
    };
    let dir = scratch.join("fork");
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    Ok(conformance::run_with(sandbox, &launcher, &dir).await.checks)
}

pub fn print_text(s: &CheckSummary) {
    for w in &s.warnings {
        println!("warning: {w}");
    }
    for e in &s.errors {
        println!("error: {e}");
    }
    if !s.active_layers.is_empty() {
        let on: Vec<&str> = s
            .active_layers
            .iter()
            .filter(|(_, a)| *a)
            .map(|(n, _)| *n)
            .collect();
        let off: Vec<&str> = s
            .active_layers
            .iter()
            .filter(|(_, a)| !*a)
            .map(|(n, _)| *n)
            .collect();
        println!(
            "active layers: {}",
            if on.is_empty() {
                "none".into()
            } else {
                on.join(", ")
            }
        );
        if !off.is_empty() {
            println!("inactive layers: {}", off.join(", "));
        }
    }
    print_checks(&s.checks);
    if let Some(f) = &s.fork_checks {
        println!("through the fork spawner of endpoint {}:", f.endpoint);
        print_checks(&f.checks);
    }
}

fn print_checks(checks: &[conformance::CheckResult]) {
    for c in checks {
        match &c.outcome {
            Outcome::Pass => println!("  pass  {}", c.name),
            Outcome::Skipped(why) => println!("  skip  {} ({why})", c.name),
            Outcome::Fail(why) => println!("  FAIL  {}: {why}", c.name),
        }
    }
}
