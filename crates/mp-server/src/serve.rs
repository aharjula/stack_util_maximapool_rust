// SPDX-License-Identifier: GPL-3.0-or-later
//! `maximapool serve`.
//!
//! 1. Privileged, single-threaded setup: the sandbox (cgroups), the state and
//!    worker directories, a sweep of worker directories left by an earlier
//!    run, binding the port and reading the TLS key.
//! 2. Dropping every capability the active isolation layers do not need.
//!    Capabilities are per thread, so this happens before the runtime
//!    starts; its threads inherit the reduced sets.
//! 3. The runtime: endpoints are discovered and registered as building (so
//!    requests queue at once), the port serves immediately, and images are
//!    built or confirmed in the background, `max_concurrent_builds` at a time.

use crate::app::{App, EndpointInfo, ImageInfo, RequestSettings, ServerInfo};
use crate::build::Builder;
use crate::dumps::Dumper;
use mp_config::global::{LogFormat, LoggingConfig};
use mp_config::{DiscoveredEndpoint, GlobalConfig, discover_endpoints};
use mp_pool::exec::ExecSpawner;
use mp_pool::memory::SystemMemory;
use mp_pool::{Pool, PoolSettings};
use mp_sandbox::{Sandbox, SandboxSettings};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;

/// Generous: a worker normally starts in well under a second.
const WORKER_STARTUP_TIMEOUT: Duration = Duration::from_secs(60);
/// After a stop signal, in-flight requests get this long to finish.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(60);

pub fn init_logging(cfg: &LoggingConfig) {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(&cfg.level));
    let builder = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(filter);
    match cfg.format {
        LogFormat::Text => builder.init(),
        LogFormat::Json => builder.json().init(),
    }
}

type Image = <ExecSpawner as mp_pool::Spawner>::Image;

pub fn serve(cfg: GlobalConfig) -> ExitCode {
    init_logging(&cfg.logging);
    match setup_and_run(cfg) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn setup_and_run(cfg: GlobalConfig) -> Result<(), String> {
    let sandbox = Sandbox::new(SandboxSettings::from_config(&cfg)).map_err(|e| e.to_string())?;
    for w in sandbox.warnings() {
        tracing::warn!("{w}");
    }
    prepare_dirs(&cfg, &sandbox)?;
    let swept = sweep_worker_dirs(&cfg.tmp_dir);
    if swept > 0 {
        tracing::info!("removed {swept} worker directories left by an earlier run");
    }
    let listener = std::net::TcpListener::bind(cfg.listen)
        .map_err(|e| format!("cannot listen on {}: {e}", cfg.listen))?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let tls = cfg.tls.as_ref().map(crate::tls::load).transpose()?;

    let kept = sandbox
        .drop_capabilities()
        .map_err(|e| format!("cannot drop capabilities: {e}"))?;
    tracing::info!(
        "capabilities kept: {}",
        if kept.is_empty() {
            "none".to_string()
        } else {
            kept.join(", ")
        }
    );

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("cannot start the runtime: {e}"))?;
    let result = runtime.block_on(run(cfg, sandbox, listener, tls, kept));
    // Let the blocking clean-ups of the last workers finish.
    runtime.shutdown_timeout(Duration::from_secs(5));
    result
}

fn prepare_dirs(cfg: &GlobalConfig, sandbox: &Sandbox) -> Result<(), String> {
    for (what, dir) in [("state_dir", &cfg.state_dir), ("tmp_dir", &cfg.tmp_dir)] {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("cannot create {what} {}: {e}", dir.display()))?;
    }
    if sandbox.active().separate_uids {
        // Workers must pass through tmp_dir to their own directory, without
        // seeing the others.
        std::fs::set_permissions(&cfg.tmp_dir, std::fs::Permissions::from_mode(0o711))
            .map_err(|e| format!("cannot set the mode of {}: {e}", cfg.tmp_dir.display()))?;
        for (what, dir) in [("state_dir", &cfg.state_dir), ("tmp_dir", &cfg.tmp_dir)] {
            let blocked = mp_sandbox::untraversable_ancestors(dir);
            if !blocked.is_empty() {
                return Err(format!(
                    "worker uids cannot reach {what} {}: no 'x' permission for others on {}",
                    dir.display(),
                    blocked
                        .iter()
                        .map(|p| p.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
        }
    }
    Ok(())
}

/// Removes worker directories (`<endpoint>-<pid>-<n>`) whose server process
/// is gone. Returns how many were removed.
pub fn sweep_worker_dirs(tmp_dir: &Path) -> usize {
    let Ok(rd) = std::fs::read_dir(tmp_dir) else {
        return 0;
    };
    let mut removed = 0;
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let mut parts = name.rsplitn(3, '-');
        let (Some(n), Some(pid), Some(_)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        let (Ok(_), Ok(pid)) = (n.parse::<u64>(), pid.parse::<u32>()) else {
            continue;
        };
        if pid != std::process::id() && Path::new(&format!("/proc/{pid}")).exists() {
            continue;
        }
        if std::fs::remove_dir_all(e.path()).is_ok() {
            removed += 1;
        } else {
            tracing::warn!(
                "cannot remove the stale worker directory {}",
                e.path().display()
            );
        }
    }
    removed
}

async fn run(
    cfg: GlobalConfig,
    sandbox: Sandbox,
    listener: std::net::TcpListener,
    tls: Option<Arc<tokio_rustls::rustls::ServerConfig>>,
    kept: Vec<&'static str>,
) -> Result<(), String> {
    let spawner = ExecSpawner::new(
        cfg.tmp_dir.clone(),
        Arc::new(sandbox.clone()),
        WORKER_STARTUP_TIMEOUT,
    );
    let pool = Pool::new(
        spawner,
        Arc::new(SystemMemory::new()),
        PoolSettings::from_config(&cfg),
    );
    let app = Arc::new(App::new(
        pool.clone(),
        RequestSettings::from_config(&cfg),
        ServerInfo::new(sandbox.active().list(), kept, sandbox.warnings().to_vec()),
        Dumper::from_config(&cfg),
    ));

    let discovery =
        discover_endpoints(&cfg.endpoints_dir).map_err(|e| format!("endpoints directory: {e}"))?;
    for s in &discovery.skipped {
        tracing::warn!("skipped: {s}");
    }
    if discovery.endpoints.is_empty() {
        tracing::warn!("no endpoints found in {}", cfg.endpoints_dir.display());
    }
    let to_build = register_endpoints(&app, &cfg, discovery.endpoints);

    let router = crate::http::router(app.clone());
    let tcp = tokio::net::TcpListener::from_std(listener).map_err(|e| e.to_string())?;
    let addr = tcp.local_addr().map_err(|e| e.to_string())?;
    tracing::info!(
        "listening on {}{addr}",
        if tls.is_some() { "https://" } else { "http://" }
    );

    tokio::spawn(build_all(app.clone(), cfg.clone(), sandbox, to_build));

    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        stop_signal().await;
        tracing::info!("stopping: no new connections; in-flight requests may finish");
        let _ = stop_tx.send(true);
    });
    let mut graceful = stop_rx.clone();
    let shutdown = async move {
        let _ = graceful.wait_for(|s| *s).await;
    };
    let mut deadline = stop_rx;
    let hard_stop = async move {
        let _ = deadline.wait_for(|s| *s).await;
        tokio::time::sleep(SHUTDOWN_GRACE).await;
        tracing::warn!("in-flight requests did not finish in {SHUTDOWN_GRACE:?}; stopping anyway");
    };
    let served = async {
        match tls {
            Some(config) => {
                let l = crate::tls::TlsListener::new(tcp, config).map_err(|e| e.to_string())?;
                axum::serve(l, router)
                    .with_graceful_shutdown(shutdown)
                    .await
            }
            None => {
                axum::serve(tcp, router)
                    .with_graceful_shutdown(shutdown)
                    .await
            }
        }
        .map_err(|e| format!("server error: {e}"))
    };
    let result = tokio::select! {
        r = served => r,
        _ = hard_stop => Ok(()),
    };
    pool.shutdown();
    tokio::time::sleep(Duration::from_millis(200)).await;
    result
}

async fn stop_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
    tokio::select! {
        _ = term.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
}

/// Registers every endpoint: broken ones as failed, the rest as building.
/// Returns those to build.
fn register_endpoints(
    app: &App<ExecSpawner>,
    cfg: &GlobalConfig,
    endpoints: Vec<DiscoveredEndpoint>,
) -> Vec<DiscoveredEndpoint> {
    let mut to_build = Vec::new();
    for ep in endpoints {
        for w in &ep.warnings {
            tracing::warn!("/{}/: {w}", ep.name);
        }
        let src = match &ep.outcome {
            Ok(src) => src,
            Err(problems) => {
                let error = problems.join("; ");
                tracing::error!("/{}/ cannot be served: {error}", ep.name);
                app.endpoint_failed(&ep.name, error, ep.warnings.clone());
                continue;
            }
        };
        if let Some(auth) = &src.config.auth
            && let Err(e) = crate::auth::validate_users(&auth.users)
        {
            let error = format!("endpoint.toml: {e}");
            tracing::error!("/{}/ cannot be served: {error}", ep.name);
            app.endpoint_failed(&ep.name, error, ep.warnings.clone());
            continue;
        }
        let info = EndpointInfo {
            auth: src.config.auth.as_ref().map(|a| a.users.clone()),
            max_request_timeout: src
                .config
                .max_request_timeout
                .unwrap_or(cfg.limits.max_request_timeout),
            warnings: ep.warnings.clone(),
            ..EndpointInfo::default()
        };
        app.endpoint_building(&ep.name, info, src.config.floor);
        to_build.push(ep);
    }
    to_build
}

/// Probes the binaries once, then builds the endpoints concurrently.
async fn build_all(
    app: Arc<App<ExecSpawner>>,
    cfg: GlobalConfig,
    sandbox: Sandbox,
    endpoints: Vec<DiscoveredEndpoint>,
) {
    if endpoints.is_empty() {
        return;
    }
    let (mut errors, mut warnings, mut installs) = (Vec::new(), Vec::new(), Vec::new());
    let builder = Builder::prepare(&cfg, sandbox, &mut errors, &mut warnings, &mut installs).await;
    for i in &installs {
        tracing::info!("found {i}");
    }
    for w in &warnings {
        tracing::warn!("{w}");
    }
    for e in &errors {
        tracing::error!("{e}");
    }
    let Some(builder) = builder else {
        for ep in &endpoints {
            app.endpoint_failed(&ep.name, errors.join("; "), ep.warnings.clone());
        }
        return;
    };
    let builder = Arc::new(builder);
    let permits = Arc::new(Semaphore::new(cfg.limits.max_concurrent_builds as usize));
    let mut tasks = tokio::task::JoinSet::new();
    for ep in endpoints {
        let (app, builder, permits) = (app.clone(), builder.clone(), permits.clone());
        tasks.spawn(async move {
            let _permit = permits.acquire_owned().await.expect("semaphore open");
            let floor = ep.outcome.as_ref().ok().and_then(|s| s.config.floor);
            tracing::info!("/{}/: checking the image", ep.name);
            let (report, manifest) = builder.build_endpoint(&ep, false).await;
            for w in &report.warnings {
                tracing::warn!("/{}/: {w}", ep.name);
            }
            match manifest {
                Some(m) => {
                    tracing::info!(
                        "/{}/: ready ({}, Maxima {} on {})",
                        ep.name,
                        report.status,
                        m.maxima_version,
                        m.lisp
                    );
                    let info = ImageInfo::from(&m);
                    app.endpoint_ready(&ep.name, m as Image, info, floor, report.warnings);
                }
                None => {
                    let mut error = report.error.unwrap_or_else(|| "the build failed".into());
                    if let Some(log) = &report.log {
                        error.push_str(&format!(" (log: {log})"));
                    }
                    tracing::error!("/{}/: {error}", ep.name);
                    app.endpoint_failed(&ep.name, error, report.warnings);
                }
            }
        });
    }
    while tasks.join_next().await.is_some() {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sweeps_only_dead_servers_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let alive = format!("ep-{}-3", std::process::id());
        // pid 1 is alive; a huge pid is not.
        for n in [
            "ep-1-0",
            "ep-4000000000-1",
            "other",
            "e-p-4000000001-7",
            alive.as_str(),
        ] {
            std::fs::create_dir(dir.path().join(n)).unwrap();
        }
        assert_eq!(sweep_worker_dirs(dir.path()), 3);
        let mut left: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, ["ep-1-0", "other"]);
    }
}
