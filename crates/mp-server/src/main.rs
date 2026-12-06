// SPDX-License-Identifier: GPL-3.0-or-later
//! The `maximapool` command.
//!
//! * `check`: load the configuration, resolve the Maxima binaries, discover
//!   the endpoints and fingerprint their sources, without starting any
//!   process. Useful before the first start and after editing the
//!   configuration.
//! * `build [ENDPOINT...] [--force]`: probe the Maxima binaries and build, or
//!   confirm, each endpoint's image, as the server would at startup.
//! * `sandbox-check [--fork ENDPOINT]`: report the active isolation layers
//!   and verify each one from inside a sandbox.
//! * `serve`: run the server.
//! * `status`, `reload [ENDPOINT...]`: talk to a running server over its admin
//!   socket; `reload` exits with 0 only if every affected endpoint ends up
//!   ready.
//!
//! Every command takes `--config` (default `/etc/maximapool/maximapool.toml`)
//! and most take `--json` for machine-readable output. Exit status 0 means no
//! errors were found.

use clap::{Parser, Subcommand};
use mp_config::discovery::Maximalocal;
use mp_config::{
    DEFAULT_CONFIG_PATH, GlobalConfig, MaximaBinaries, discover_endpoints,
    fingerprint_endpoint_sources, resolve_maxima_binaries,
};
use mp_server::{build, client, sandbox_check, serve};
use serde::Serialize;
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser)]
#[command(
    name = "maximapool",
    version,
    about = "A process pool of sandboxed Maxima processes for STACK"
)]
struct Cli {
    /// Global configuration file.
    #[arg(short, long, global = true, default_value = DEFAULT_CONFIG_PATH)]
    config: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the server: build or confirm the images and serve requests.
    Serve,
    /// Show the state of a running server.
    Status {
        /// Admin socket; by default the one in the configuration.
        #[arg(long)]
        socket: Option<PathBuf>,
        /// Print the status as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Make a running server re-read its configuration and bring endpoints
    /// up to date; exits 0 only if every affected endpoint is ready.
    Reload {
        /// Endpoints to reload; all when none are given.
        endpoints: Vec<String>,
        /// Admin socket; by default the one in the configuration.
        #[arg(long)]
        socket: Option<PathBuf>,
        /// Print the progress events as JSON lines.
        #[arg(long)]
        json: bool,
    },
    /// Validate the configuration and the endpoint directories.
    Check {
        /// Print the report as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show the active isolation layers and verify them from inside.
    SandboxCheck {
        /// Print the report as JSON.
        #[arg(long)]
        json: bool,
        /// Also run the checks through this endpoint's fork spawner (its
        /// image must be built, on SBCL).
        #[arg(long, value_name = "ENDPOINT")]
        fork: Option<String>,
    },
    /// Build the image of each endpoint whose sources or Maxima changed.
    Build {
        /// Endpoints to build; all when none are given.
        endpoints: Vec<String>,
        /// Rebuild even when the image is up to date.
        #[arg(long)]
        force: bool,
        /// Print the report as JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Serialize, Default)]
struct Report {
    config: String,
    errors: Vec<String>,
    warnings: Vec<String>,
    maxima_binaries: Vec<String>,
    maxima_binaries_source: Option<&'static str>,
    endpoints: Vec<EndpointReport>,
    skipped: Vec<String>,
}

#[derive(Serialize)]
struct EndpointReport {
    name: String,
    dir: String,
    ok: bool,
    problems: Vec<String>,
    warnings: Vec<String>,
    source_fingerprint: Option<String>,
    /// "supplied", or "generated" from the STACK sources.
    maximalocal: Option<&'static str>,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if let Command::Serve = cli.command {
        let Some(cfg) = load_config(&cli.config) else {
            return ExitCode::FAILURE;
        };
        if let Some(code) = mp_server::init::fork_if_pid1() {
            return code;
        }
        return serve::serve(cfg, &cli.config);
    }
    let socket = |explicit: &Option<PathBuf>| -> Option<PathBuf> {
        match explicit {
            Some(p) => Some(p.clone()),
            None => load_config(&cli.config).map(|c| c.admin_socket),
        }
    };
    match &cli.command {
        Command::Status { socket: s, json } => {
            let Some(path) = socket(s) else {
                return ExitCode::FAILURE;
            };
            return client::status(&path, *json);
        }
        Command::Reload {
            endpoints,
            socket: s,
            json,
        } => {
            let Some(path) = socket(s) else {
                return ExitCode::FAILURE;
            };
            return client::reload(&path, endpoints, *json);
        }
        _ => {}
    }
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .init();
    match cli.command {
        Command::Serve | Command::Status { .. } | Command::Reload { .. } => {
            unreachable!("handled above")
        }
        Command::Check { json } => check(&cli.config, json),
        Command::SandboxCheck { json, fork } => {
            let Some(cfg) = load_config(&cli.config) else {
                return ExitCode::FAILURE;
            };
            let summary = runtime().block_on(sandbox_check::sandbox_check(&cfg, fork.as_deref()));
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&summary).expect("summary serialises")
                );
            } else {
                sandbox_check::print_text(&summary);
            }
            if summary.failed() {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            }
        }
        Command::Build {
            endpoints,
            force,
            json,
        } => {
            let Some(cfg) = load_config(&cli.config) else {
                return ExitCode::FAILURE;
            };
            let summary = runtime().block_on(build::build(&cfg, &endpoints, force));
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&summary).expect("summary serialises")
                );
            } else {
                build::print_text(&summary);
            }
            if summary.failed() {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            }
        }
    }
}

fn load_config(path: &std::path::Path) -> Option<GlobalConfig> {
    GlobalConfig::load(path)
        .inspect_err(|e| eprintln!("error: {e}"))
        .ok()
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime")
}

fn check(config_path: &std::path::Path, json: bool) -> ExitCode {
    let mut report = Report {
        config: config_path.display().to_string(),
        ..Report::default()
    };
    match GlobalConfig::load(config_path) {
        Ok(cfg) => fill_report(&cfg, &mut report),
        Err(e) => report.errors.push(e.to_string()),
    }

    let failed = !report.errors.is_empty() || report.endpoints.iter().any(|e| !e.ok);
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).expect("report serialises")
        );
    } else {
        print_text(&report);
    }
    if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

fn fill_report(cfg: &GlobalConfig, report: &mut Report) {
    let bins = resolve_maxima_binaries(cfg);
    report.warnings.extend(bins.warnings);
    report.errors.extend(bins.errors);
    if let Some(b) = &bins.binaries {
        report.maxima_binaries_source = Some(match b {
            MaximaBinaries::Configured(_) => "configured",
            MaximaBinaries::DefaultFromPath(_) => "default from PATH",
        });
        report.maxima_binaries = b.paths().iter().map(|p| p.display().to_string()).collect();
    }

    let discovery = match discover_endpoints(&cfg.endpoints_dir) {
        Ok(d) => d,
        Err(e) => {
            report.errors.push(format!("endpoints directory: {e}"));
            return;
        }
    };
    if discovery.endpoints.is_empty() {
        report.warnings.push(format!(
            "no endpoints found in {}",
            cfg.endpoints_dir.display()
        ));
    }
    report.skipped = discovery.skipped;
    for ep in discovery.endpoints {
        let mut problems = Vec::new();
        let mut fingerprint = None;
        let mut maximalocal = None;
        let mut warnings = ep.warnings;
        match &ep.outcome {
            Ok(src) => {
                match fingerprint_endpoint_sources(src) {
                    Ok(b) => fingerprint = Some(b.finish().to_hex()),
                    Err(e) => problems.push(format!("cannot read sources: {e}")),
                }
                maximalocal = Some(match &src.maximalocal {
                    Maximalocal::File(p) => {
                        match std::fs::read_to_string(p) {
                            Ok(text) => warnings.extend(
                                mp_maxima::maximalocal::supplied_units_warning(&text, &src.dir),
                            ),
                            Err(e) => problems.push(format!("cannot read {}: {e}", p.display())),
                        }
                        "supplied"
                    }
                    Maximalocal::Generated {
                        installhelper,
                        units,
                    } => {
                        // The build fills in the real values; this only
                        // proves that this STACK version can be generated.
                        let site = mp_maxima::maximalocal::SiteSettings {
                            stack_maxima_dir: "/",
                            logs_dir: "/",
                            tmp_dir: "/",
                            plots_dir: "/",
                            platform: "server",
                            maxima_version: "5.0.0",
                            gnuplot: "gnuplot",
                            libraries: &[],
                            generated: "",
                        };
                        if let Err(e) =
                            mp_maxima::maximalocal::generate_for(installhelper, units, &site)
                        {
                            problems.push(e.to_string());
                        }
                        "generated"
                    }
                });
            }
            Err(p) => problems.extend(p.iter().cloned()),
        }
        report.endpoints.push(EndpointReport {
            name: ep.name,
            dir: ep.dir.display().to_string(),
            ok: problems.is_empty(),
            problems,
            warnings,
            source_fingerprint: fingerprint,
            maximalocal,
        });
    }
}

fn print_text(r: &Report) {
    println!("Configuration: {}", r.config);
    if let Some(src) = r.maxima_binaries_source {
        println!("Maxima binaries ({src}):");
        for b in &r.maxima_binaries {
            println!("  {b}");
        }
    }
    for w in &r.warnings {
        println!("warning: {w}");
    }
    for e in &r.errors {
        println!("error: {e}");
    }
    for s in &r.skipped {
        println!("skipped: {s}");
    }
    for ep in &r.endpoints {
        let state = if ep.ok { "ok" } else { "FAILED" };
        println!("endpoint /{}/ [{state}]  {}", ep.name, ep.dir);
        if let Some(fp) = &ep.source_fingerprint {
            println!("  sources: {}", &fp[..16]);
        }
        match ep.maximalocal {
            Some("generated") => println!("  maximalocal.mac: generated from the STACK sources"),
            Some(m) => println!("  maximalocal.mac: {m}"),
            None => {}
        }
        for w in &ep.warnings {
            println!("  warning: {w}");
        }
        for p in &ep.problems {
            println!("  error: {p}");
        }
    }
}
