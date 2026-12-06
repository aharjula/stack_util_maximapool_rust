// SPDX-License-Identifier: GPL-3.0-or-later
//! `maximapool build`, and the image building that startup and reload share.
//!
//! Building an endpoint's image takes these steps:
//!
//! 1. Probe the configured Maxima binaries for the (version, Lisp) pairs they
//!    offer ([`mp_maxima::probe`]); the results are cached by binary identity
//!    in the state directory, so this is quick after the first time.
//! 2. Read the Maxima versions the endpoint's STACK supports from its
//!    `settings.php` and choose an installation
//!    ([`mp_maxima::select`]).
//! 3. Rewrite the endpoint's `maximalocal.mac` for server use
//!    ([`mp_maxima::rewrite`]) and resolve the gnuplot command.
//! 4. Build the saved image and smoke-test it, or find an image with the same
//!    fingerprint already built ([`mp_maxima::image::ensure_image`]).
//!
//! Every Maxima process started for this runs under the sandbox, as workers
//! do. The command-line builds endpoints one after another and prints a
//! summary (or JSON); the server runs [`Builder::build_endpoint`]
//! concurrently, up to `limits.max_concurrent_builds` at a time, and
//! endpoints with queued requests first.

use mp_config::binaries::find_in_path;
use mp_config::{DiscoveredEndpoint, GlobalConfig, discover_endpoints, resolve_maxima_binaries};
use mp_maxima::image::{BuildOutcome, BuildRequest, Manifest, ensure_image};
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

    let Some(builder) = Builder::prepare(
        cfg,
        sandbox,
        &mut s.errors,
        &mut s.warnings,
        &mut s.installations,
    )
    .await
    else {
        return s;
    };
    for ep in selected {
        if let Ok(src) = &ep.outcome {
            match builder.selection(src) {
                Ok((v, l)) => eprintln!("checking /{}/ (Maxima {v} on {l}) ...", ep.name),
                Err(_) => eprintln!("checking /{}/ ...", ep.name),
            }
        }
        s.endpoints.push(builder.build_endpoint(ep, force).await.0);
    }
    s
}

/// What building needs once per run: the sandbox and the probed binaries.
pub struct Builder {
    cfg: GlobalConfig,
    sandbox: Sandbox,
    probes: Vec<BinaryProbe>,
}

impl Builder {
    /// Checks the state directory and probes the Maxima binaries. Problems
    /// that make every build impossible are errors (and give `None`).
    pub async fn prepare(
        cfg: &GlobalConfig,
        sandbox: Sandbox,
        errors: &mut Vec<String>,
        warnings: &mut Vec<String>,
        installations: &mut Vec<String>,
    ) -> Option<Builder> {
        let bins = resolve_maxima_binaries(cfg);
        warnings.extend(bins.warnings);
        errors.extend(bins.errors);
        let binary_paths = bins
            .binaries
            .map(|b| b.paths().to_vec())
            .unwrap_or_default();

        if let Err(e) = std::fs::create_dir_all(&cfg.state_dir) {
            errors.push(format!(
                "cannot create state_dir {}: {e}",
                cfg.state_dir.display()
            ));
            return None;
        }
        if sandbox.active().separate_uids {
            let blocked = mp_sandbox::untraversable_ancestors(&cfg.state_dir);
            if !blocked.is_empty() {
                errors.push(format!(
                    "worker uids cannot reach state_dir {}: no 'x' permission for others on {}",
                    cfg.state_dir.display(),
                    blocked
                        .iter()
                        .map(|p| p.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
                return None;
            }
        }
        let probes = probe(
            &binary_paths,
            &cfg.state_dir,
            &sandbox,
            errors,
            warnings,
            installations,
        )
        .await;
        Some(Builder {
            cfg: cfg.clone(),
            sandbox,
            probes,
        })
    }

    /// The Maxima version and Lisp an endpoint would be built with.
    pub fn selection(&self, src: &mp_config::EndpointSource) -> Result<(String, String), String> {
        let text = std::fs::read_to_string(&src.settings_php).map_err(|e| e.to_string())?;
        let supported = supported_maxima_versions(&text).map_err(|e| e.to_string())?;
        let p = select_installation(&self.probes, &supported, &src.config)?;
        Ok((p.version.to_string(), p.lisp.to_string()))
    }

    /// The installation and gnuplot an endpoint would be built with.
    fn inputs(
        &self,
        src: &mp_config::EndpointSource,
        warnings: &mut Vec<String>,
    ) -> Result<(&mp_maxima::probe::Probe, String), String> {
        let text = std::fs::read_to_string(&src.settings_php).map_err(|e| e.to_string())?;
        let supported = supported_maxima_versions(&text).map_err(|e| e.to_string())?;
        let install = select_installation(&self.probes, &supported, &src.config)?;
        let gnuplot_cmd = src.config.gnuplot.as_deref().unwrap_or(&self.cfg.gnuplot);
        Ok((install, resolve_gnuplot(gnuplot_cmd, warnings)))
    }

    /// The fingerprint the endpoint's image would have now, without building.
    pub fn fingerprint(&self, src: &mp_config::EndpointSource) -> Result<String, String> {
        let (install, gnuplot) = self.inputs(src, &mut Vec::new())?;
        let req = BuildRequest {
            source: src,
            install,
            state_dir: &self.cfg.state_dir,
            gnuplot: &gnuplot,
            build_timeout: self.cfg.limits.build_timeout,
            smoke_timeout: SMOKE_TIMEOUT,
            force: false,
            isolation: &self.sandbox,
        };
        mp_maxima::image::image_fingerprint(&req).map_err(|e| e.message)
    }

    /// Builds (or confirms) one endpoint's image.
    pub async fn build_endpoint(
        &self,
        ep: &DiscoveredEndpoint,
        force: bool,
    ) -> (EndpointBuild, Option<Manifest>) {
        let cfg = &self.cfg;
        let src = match &ep.outcome {
            Ok(src) => src,
            Err(problems) => {
                return (
                    EndpointBuild::failed(&ep.name, problems.join("; "), ep.warnings.clone()),
                    None,
                );
            }
        };
        let mut warnings = ep.warnings.clone();
        let (install, gnuplot) = match self.inputs(src, &mut warnings) {
            Ok(i) => i,
            Err(e) => return (EndpointBuild::failed(&ep.name, e, warnings), None),
        };
        let req = BuildRequest {
            source: src,
            install,
            state_dir: &cfg.state_dir,
            gnuplot: &gnuplot,
            build_timeout: cfg.limits.build_timeout,
            smoke_timeout: SMOKE_TIMEOUT,
            force,
            isolation: &self.sandbox,
        };
        let report = ensure_image(&req).await;
        warnings.extend(report.warnings);
        match report.outcome {
            Ok(outcome) => {
                let m = outcome.manifest().clone();
                let b = EndpointBuild {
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
                };
                (b, Some(m))
            }
            Err(e) => {
                let mut b = EndpointBuild::failed(&ep.name, e.message, warnings);
                b.log = e.log.map(|l| l.display().to_string());
                (b, None)
            }
        }
    }
}

async fn probe(
    binaries: &[std::path::PathBuf],
    state_dir: &Path,
    sandbox: &Sandbox,
    errors: &mut Vec<String>,
    warnings: &mut Vec<String>,
    installations: &mut Vec<String>,
) -> Vec<BinaryProbe> {
    let scratch = state_dir.join("probe-userdir");
    let _ = std::fs::remove_dir_all(&scratch);
    if let Err(e) = std::fs::create_dir_all(&scratch) {
        errors.push(format!("cannot create {}: {e}", scratch.display()));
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
        errors.extend(b.errors.iter().cloned());
        for p in &b.probes {
            installations.push(format!(
                "Maxima {} on {} {} ({})",
                p.version,
                p.lisp,
                p.lisp_version,
                p.binary.display()
            ));
        }
        for (v, l) in &b.unsupported {
            warnings.push(format!(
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
