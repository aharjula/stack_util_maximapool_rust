// SPDX-License-Identifier: GPL-3.0-or-later
//! `maximapool build`: probe binaries, select installations and build images.
//!
//! Endpoints are built one after another here; the server (milestone 5)
//! schedules builds with `limits.max_concurrent_builds`.

use mp_config::binaries::find_in_path;
use mp_config::{GlobalConfig, discover_endpoints, resolve_maxima_binaries};
use mp_maxima::image::{BuildOutcome, BuildRequest, ensure_image};
use mp_maxima::probe::{BinaryProbe, probe_all};
use mp_maxima::select::select_installation;
use mp_maxima::stack_sources::supported_maxima_versions;
use mp_sandbox::{Sandbox, SandboxSettings};
use serde::Serialize;
use std::path::Path;
use std::time::Duration;

const PROBE_TIMEOUT: Duration = Duration::from_secs(60);
const SMOKE_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Serialize, Default)]
pub struct BuildSummary {
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
    pub installations: Vec<String>,
    pub endpoints: Vec<EndpointBuild>,
}

#[derive(Serialize)]
pub struct EndpointBuild {
    pub name: String,
    /// "built", "up-to-date" or "failed".
    pub status: &'static str,
    pub error: Option<String>,
    pub log: Option<String>,
    pub warnings: Vec<String>,
    pub maxima_version: Option<String>,
    pub lisp: Option<String>,
    pub image: Option<String>,
    pub build_seconds: Option<f64>,
}

impl EndpointBuild {
    fn failed(name: &str, error: String, warnings: Vec<String>) -> Self {
        EndpointBuild {
            name: name.to_string(),
            status: "failed",
            error: Some(error),
            log: None,
            warnings,
            maxima_version: None,
            lisp: None,
            image: None,
            build_seconds: None,
        }
    }
}

impl BuildSummary {
    pub fn failed(&self) -> bool {
        !self.errors.is_empty() || self.endpoints.iter().any(|e| e.status == "failed")
    }
}

pub async fn build(cfg: &GlobalConfig, only: &[String], force: bool) -> BuildSummary {
    let mut s = BuildSummary::default();

    let discovery = match discover_endpoints(&cfg.endpoints_dir) {
        Ok(d) => d,
        Err(e) => {
            s.errors.push(format!("endpoints directory: {e}"));
            return s;
        }
    };
    for name in only {
        if discovery.get(name).is_none() {
            s.errors.push(format!("no endpoint named '{name}'"));
        }
    }
    let selected: Vec<_> = discovery
        .endpoints
        .iter()
        .filter(|e| only.is_empty() || only.contains(&e.name))
        .collect();
    if selected.is_empty() {
        if only.is_empty() {
            s.warnings.push(format!(
                "no endpoints found in {}",
                cfg.endpoints_dir.display()
            ));
        }
        return s;
    }

    let sandbox = match Sandbox::new(SandboxSettings::from_config(cfg)) {
        Ok(s) => s,
        Err(e) => {
            s.errors.push(e.to_string());
            return s;
        }
    };
    s.warnings.extend(sandbox.warnings().iter().cloned());

    let bins = resolve_maxima_binaries(cfg);
    s.warnings.extend(bins.warnings);
    s.errors.extend(bins.errors);
    let binary_paths = bins
        .binaries
        .map(|b| b.paths().to_vec())
        .unwrap_or_default();

    if let Err(e) = std::fs::create_dir_all(&cfg.state_dir) {
        s.errors.push(format!(
            "cannot create state_dir {}: {e}",
            cfg.state_dir.display()
        ));
        return s;
    }
    if sandbox.active().separate_uids {
        let blocked = mp_sandbox::untraversable_ancestors(&cfg.state_dir);
        if !blocked.is_empty() {
            s.errors.push(format!(
                "worker uids cannot reach state_dir {}: no 'x' permission for others on {}",
                cfg.state_dir.display(),
                blocked
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
            return s;
        }
    }
    let probes = probe(&binary_paths, &cfg.state_dir, &sandbox, &mut s).await;

    for ep in selected {
        let src = match &ep.outcome {
            Ok(src) => src,
            Err(problems) => {
                s.endpoints.push(EndpointBuild::failed(
                    &ep.name,
                    problems.join("; "),
                    ep.warnings.clone(),
                ));
                continue;
            }
        };
        let mut warnings = ep.warnings.clone();
        let supported = match std::fs::read_to_string(&src.settings_php)
            .map_err(|e| e.to_string())
            .and_then(|t| supported_maxima_versions(&t).map_err(|e| e.to_string()))
        {
            Ok(v) => v,
            Err(e) => {
                s.endpoints
                    .push(EndpointBuild::failed(&ep.name, e, warnings));
                continue;
            }
        };
        let install = match select_installation(&probes, &supported, &src.config) {
            Ok(p) => p,
            Err(e) => {
                s.endpoints
                    .push(EndpointBuild::failed(&ep.name, e, warnings));
                continue;
            }
        };
        let gnuplot_cmd = src.config.gnuplot.as_deref().unwrap_or(&cfg.gnuplot);
        let gnuplot = resolve_gnuplot(gnuplot_cmd, &mut warnings);
        let req = BuildRequest {
            source: src,
            install,
            state_dir: &cfg.state_dir,
            gnuplot: &gnuplot,
            build_timeout: cfg.limits.build_timeout,
            smoke_timeout: SMOKE_TIMEOUT,
            force,
            isolation: &sandbox,
        };
        eprintln!(
            "checking /{}/ (Maxima {} on {}) ...",
            ep.name, install.version, install.lisp
        );
        let report = ensure_image(&req).await;
        warnings.extend(report.warnings);
        s.endpoints.push(match report.outcome {
            Ok(outcome) => {
                let m = outcome.manifest();
                EndpointBuild {
                    name: ep.name.clone(),
                    status: match outcome {
                        BuildOutcome::Built(_) => "built",
                        BuildOutcome::UpToDate(_) => "up-to-date",
                    },
                    error: None,
                    log: None,
                    warnings,
                    maxima_version: Some(m.maxima_version.to_string()),
                    lisp: Some(m.lisp.to_string()),
                    image: Some(m.image_dir.display().to_string()),
                    build_seconds: Some(m.build_seconds),
                }
            }
            Err(e) => {
                let mut b = EndpointBuild::failed(&ep.name, e.message, warnings);
                b.log = e.log.map(|l| l.display().to_string());
                b
            }
        });
    }
    s
}

async fn probe(
    binaries: &[std::path::PathBuf],
    state_dir: &Path,
    sandbox: &Sandbox,
    s: &mut BuildSummary,
) -> Vec<BinaryProbe> {
    let scratch = state_dir.join("probe-userdir");
    let _ = std::fs::remove_dir_all(&scratch);
    if let Err(e) = std::fs::create_dir_all(&scratch) {
        s.errors
            .push(format!("cannot create {}: {e}", scratch.display()));
        return Vec::new();
    }
    let probes = probe_all(
        binaries,
        &state_dir.join("probe-cache.json"),
        &scratch,
        PROBE_TIMEOUT,
        sandbox,
    )
    .await;
    for b in &probes {
        s.errors.extend(b.errors.iter().cloned());
        for p in &b.probes {
            s.installations.push(format!(
                "Maxima {} on {} {} ({})",
                p.version,
                p.lisp,
                p.lisp_version,
                p.binary.display()
            ));
        }
        for (v, l) in &b.unsupported {
            s.warnings.push(format!(
                "{}: Maxima {v} on {l} is ignored; images can only be built for sbcl, clisp and gcl",
                b.binary.display()
            ));
        }
    }
    probes
}

fn resolve_gnuplot(configured: &str, warnings: &mut Vec<String>) -> String {
    if configured.contains('/') {
        return configured.to_string();
    }
    match find_in_path(configured, std::env::var_os("PATH").as_deref()) {
        Some(p) => p.display().to_string(),
        None => {
            warnings.push(format!(
                "gnuplot '{configured}' was not found in PATH; plots will fail"
            ));
            configured.to_string()
        }
    }
}

pub fn print_text(s: &BuildSummary) {
    for i in &s.installations {
        println!("found: {i}");
    }
    for w in &s.warnings {
        println!("warning: {w}");
    }
    for e in &s.errors {
        println!("error: {e}");
    }
    for ep in &s.endpoints {
        match (&ep.maxima_version, &ep.lisp) {
            (Some(v), Some(l)) => println!(
                "endpoint /{}/ [{}] Maxima {v} on {l}, {:.1}s",
                ep.name,
                ep.status,
                ep.build_seconds.unwrap_or_default()
            ),
            _ => println!("endpoint /{}/ [{}]", ep.name, ep.status),
        }
        for w in &ep.warnings {
            println!("  warning: {w}");
        }
        if let Some(e) = &ep.error {
            for (i, line) in e.lines().enumerate() {
                println!("  {}{line}", if i == 0 { "error: " } else { "    " });
            }
        }
        if let Some(l) = &ep.log {
            println!("  log: {l}");
        }
    }
}
