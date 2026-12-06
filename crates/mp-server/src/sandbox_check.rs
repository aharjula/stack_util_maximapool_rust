// SPDX-License-Identifier: GPL-3.0-or-later
//! `maximapool sandbox-check`: shows which isolation layers are active and
//! proves them with the conformance checks.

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
}

impl CheckSummary {
    pub fn failed(&self) -> bool {
        !self.errors.is_empty()
            || self
                .checks
                .iter()
                .any(|c| matches!(c.outcome, Outcome::Fail(_)))
    }
}

pub async fn sandbox_check(cfg: &GlobalConfig) -> CheckSummary {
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
    let _ = std::fs::remove_dir_all(&scratch);
    s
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
    for c in &s.checks {
        match &c.outcome {
            Outcome::Pass => println!("  pass  {}", c.name),
            Outcome::Skipped(why) => println!("  skip  {} ({why})", c.name),
            Outcome::Fail(why) => println!("  FAIL  {}: {why}", c.name),
        }
    }
}
