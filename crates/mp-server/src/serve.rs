// SPDX-License-Identifier: GPL-3.0-or-later
//! `maximapool serve`: the long-running server.
//!
//! Start-up has three phases, in this order on purpose:
//!
//! 1. **Privileged, single-threaded setup.** The sandbox is set up from
//!    `[isolation]` (creating the cgroup layout, checking that every enabled
//!    layer can be applied, failing otherwise). The state and worker
//!    directories are created with the permissions workers need, and worker
//!    directories left behind by an earlier run that crashed are removed. The
//!    TCP port and the admin socket are bound and the TLS key is read, so
//!    those may need root (a port below 1024, a key readable by root only).
//! 2. **Dropping privileges.** The process keeps only the capabilities the
//!    active isolation layers need ([`mp_sandbox::Sandbox::drop_capabilities`]):
//!    the bounding set is reduced, the ambient and inheritable sets are
//!    cleared, and the effective and permitted sets are reduced. Capabilities
//!    belong to threads, so this has to happen before the async runtime starts
//!    any; its threads inherit the reduced sets.
//! 3. **Serving.** The runtime starts with the pool, the shared application
//!    state and the HTTP router. The port and the admin socket answer at once.
//!    Every discovered endpoint is registered as building, so that its
//!    requests queue, and its image is built or found up to date in the
//!    background ([`crate::reload::Server::startup`]). For systemd, `READY=1`
//!    is sent at this point ([`crate::notify`]), not after the builds, which
//!    can take minutes.
//!
//! On `SIGTERM` or `SIGINT` the server stops accepting connections. Requests
//! already received, including those still queued for a worker, get up to 60
//! seconds to finish. Then the pool shuts down, which kills its ready
//! workers, and the admin socket file is removed.

use crate::app::{App, RequestSettings, ServerInfo};
use crate::dumps::Dumper;
use crate::reload::{Server, Sink};
use mp_config::global::{LogFormat, LoggingConfig};
use mp_config::{GlobalConfig, discover_endpoints};
use mp_pool::exec::ExecSpawner;
use mp_pool::memory::SystemMemory;
use mp_pool::{Pool, PoolSettings};
use mp_sandbox::{Sandbox, SandboxSettings};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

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

pub fn serve(cfg: GlobalConfig, config_path: &Path) -> ExitCode {
    init_logging(&cfg.logging);
    let config_path =
        std::path::absolute(config_path).unwrap_or_else(|_| config_path.to_path_buf());
    match setup_and_run(cfg, config_path) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn setup_and_run(cfg: GlobalConfig, config_path: PathBuf) -> Result<(), String> {
    crate::notify::init();
    let sandbox = Sandbox::new(SandboxSettings::from_config(&cfg)).map_err(|e| e.to_string())?;
    for w in sandbox.warnings() {
        tracing::warn!("{w}");
    }
    prepare_dirs(&cfg, &sandbox)?;
    let swept = sweep_worker_dirs(&cfg.tmp_dir);
    if swept > 0 {
        tracing::info!("removed {swept} worker directories left by an earlier run");
    }
    let listener = std::net::TcpListener::bind(cfg.listen).map_err(|e| {
        let hint = if e.kind() == std::io::ErrorKind::PermissionDenied && cfg.listen.port() < 1024 {
            " (a port below 1024 needs CAP_NET_BIND_SERVICE: add it to CapabilityBoundingSet= \
             in the systemd unit, as the packaged unit does; the server drops it after binding)"
        } else {
            ""
        };
        format!("cannot listen on {}: {e}{hint}", cfg.listen)
    })?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let tls = cfg.tls.as_ref().map(crate::tls::load).transpose()?;
    let admin = crate::admin::bind(&cfg.admin_socket, cfg.admin_group.as_deref())?;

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
    let socket = cfg.admin_socket.clone();
    let result = runtime.block_on(run(cfg, config_path, sandbox, listener, admin, tls, kept));
    let _ = std::fs::remove_file(&socket);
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
    config_path: PathBuf,
    sandbox: Sandbox,
    listener: std::net::TcpListener,
    admin: std::os::unix::net::UnixListener,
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

    // A missing or unreadable endpoints directory is a configuration error.
    discover_endpoints(&cfg.endpoints_dir).map_err(|e| format!("endpoints directory: {e}"))?;
    let server = Arc::new(Server::new(app.clone(), sandbox, config_path, cfg.clone()));

    let router = crate::http::router(app.clone());
    let tcp = tokio::net::TcpListener::from_std(listener).map_err(|e| e.to_string())?;
    let addr = tcp.local_addr().map_err(|e| e.to_string())?;
    tracing::info!(
        "listening on {}{addr}",
        if tls.is_some() { "https://" } else { "http://" }
    );

    let admin = tokio::net::UnixListener::from_std(admin).map_err(|e| e.to_string())?;
    tracing::info!("admin socket {}", cfg.admin_socket.display());
    tokio::spawn(crate::admin::serve(admin, server.clone()));
    let s = server.clone();
    tokio::spawn(async move { s.startup(&Sink::log_only()).await });
    crate::notify::status("building the endpoint images");
    crate::notify::ready();

    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        stop_signal().await;
        tracing::info!("stopping: no new connections; in-flight requests may finish");
        crate::notify::stopping();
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
