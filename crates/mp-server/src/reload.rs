// SPDX-License-Identifier: GPL-3.0-or-later
//! Startup and reload: bringing the served endpoints in line with the
//! configuration on disk.
//!
//! [`Server::startup`] and [`Server::reload`] run the same reconciliation:
//! discover the endpoint directories, decide for each endpoint what has to
//! happen, apply every decision, then build what needs building, reporting
//! each step as an [`Event`]. At startup the events go to the log; for a
//! reload they also stream back to the `maximapool reload` client over the
//! admin socket.
//!
//! # The decision per endpoint
//!
//! For each endpoint the server computes the fingerprint its image would have
//! now, without building anything: a hash over the STACK sources, the
//! `maximalocal.mac`, the selected Maxima binary, version and Lisp, the
//! rewritten text and the libraries ([`mp_maxima::image::image_fingerprint`]).
//! That gives an [`Action`] ([`classify`]):
//!
//! * the same fingerprint as the image that serves: *unchanged*, or
//!   *settings updated* if only authentication, the timeout cap or the floor
//!   changed, which applies without touching the workers;
//! * a different fingerprint, or an endpoint that is building or failed:
//!   rebuild;
//! * a different spawner (exec or fork): the endpoint goes through the build
//!   path, which finds its image on disk up to date and starts serving it with
//!   the new spawner;
//! * no fingerprint at all (unreadable sources, no suitable Maxima): the
//!   endpoint fails at once;
//! * a directory that is new: added and built;
//! * a directory that is gone: removed; its name answers `404` once its
//!   in-flight requests are done.
//!
//! Every decision is applied before the first build starts, so no endpoint
//! that is about to change keeps serving its old image while others build.
//! An endpoint whose image would change stops serving its old image at once
//! (fail closed): its requests queue until the new image is ready, or get
//! `500` if the build fails. The old image is never used again. A reload that
//! undoes a change finds the earlier image on disk and uses it without a
//! build.
//!
//! # The global configuration on reload
//!
//! A reload first re-reads `maximapool.toml`. Settings that only take effect
//! at start (the listen address, TLS, the paths, the admin socket, the
//! isolation layers, logging, and the limits the sandbox derives its resource
//! limits from) keep their old values and are reported as errors, so the
//! reload exits with failure and the administrator knows a restart is needed.
//! Everything else (the Maxima binaries, gnuplot, the pool settings, request
//! defaults, the ready-worker age, the number of concurrent builds and the
//! debug settings) applies at once ([`restart_only_changes`],
//! [`effective_config`]).
//!
//! Reloads run one at a time; a reload sent while the startup builds still
//! run waits for them. A reload keeps going if its client disconnects.

use crate::app::{App, EndpointInfo, ImageInfo, RequestSettings};
use crate::build::Builder;
use crate::dumps::Dumper;
use mp_config::{DiscoveredEndpoint, GlobalConfig, discover_endpoints};
use mp_pool::exec::ExecSpawner;
use mp_sandbox::Sandbox;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::{Semaphore, mpsc};

/// Progress of a startup or reload, as streamed to `maximapool reload`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    /// Which endpoints this run covers (empty: all).
    Started { endpoints: Vec<String> },
    /// Another reload is in progress; this one waits for it.
    Waiting,
    Warning {
        endpoint: Option<String>,
        message: String,
    },
    Error {
        endpoint: Option<String>,
        message: String,
    },
    /// What happens to an endpoint: `unchanged`, `settings-updated`,
    /// `added`, `building`, `rebuilding` or `removed`.
    Endpoint { name: String, action: String },
    Ready {
        name: String,
        status: String,
        maxima_version: String,
        lisp: String,
    },
    Failed {
        name: String,
        error: String,
        log: Option<String>,
    },
    /// The answer to `status`.
    Status { status: serde_json::Value },
    /// The end: `ok` only if everything reached its goal.
    Done {
        ok: bool,
        ready: Vec<String>,
        failed: Vec<String>,
    },
}

/// Where events go: always to the log, and to a client if one listens.
#[derive(Clone, Default)]
pub struct Sink {
    tx: Option<mpsc::UnboundedSender<Event>>,
}

impl Sink {
    pub fn log_only() -> Self {
        Sink { tx: None }
    }

    pub fn channel() -> (Self, mpsc::UnboundedReceiver<Event>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Sink { tx: Some(tx) }, rx)
    }

    pub fn emit(&self, e: Event) {
        let ep = |n: &Option<String>| n.as_ref().map(|n| format!("/{n}/: ")).unwrap_or_default();
        match &e {
            Event::Started { endpoints } if endpoints.is_empty() => {
                tracing::info!("reload: all endpoints")
            }
            Event::Started { endpoints } => tracing::info!("reload: {}", endpoints.join(", ")),
            Event::Waiting => tracing::info!("reload: waiting for the previous reload"),
            Event::Warning { endpoint, message } => tracing::warn!("{}{message}", ep(endpoint)),
            Event::Error { endpoint, message } => tracing::error!("{}{message}", ep(endpoint)),
            Event::Endpoint { name, action } => tracing::info!("/{name}/: {action}"),
            Event::Ready {
                name,
                status,
                maxima_version,
                lisp,
            } => tracing::info!("/{name}/: ready ({status}, Maxima {maxima_version} on {lisp})"),
            Event::Failed { name, error, log } => match log {
                Some(l) => tracing::error!("/{name}/: {error} (log: {l})"),
                None => tracing::error!("/{name}/: {error}"),
            },
            Event::Status { .. } => {}
            Event::Done { ok, ready, failed } => {
                if *ok {
                    tracing::info!("endpoints ready: {}", ready.join(", "));
                } else if failed.is_empty() {
                    tracing::warn!("finished with errors");
                } else {
                    tracing::warn!(
                        "finished with errors; failed endpoints: {}",
                        failed.join(", ")
                    );
                }
            }
        }
        if let Some(tx) = &self.tx {
            let _ = tx.send(e);
        }
    }
}

/// Global settings that are fixed at start: the listener, the paths, and
/// everything the sandbox derived its limits from.
pub fn restart_only_changes(old: &GlobalConfig, new: &GlobalConfig) -> Vec<&'static str> {
    let mut v = Vec::new();
    let mut check = |changed: bool, name: &'static str| {
        if changed {
            v.push(name);
        }
    };
    check(old.listen != new.listen, "listen");
    check(old.tls != new.tls, "tls");
    check(old.endpoints_dir != new.endpoints_dir, "endpoints_dir");
    check(old.state_dir != new.state_dir, "state_dir");
    check(old.tmp_dir != new.tmp_dir, "tmp_dir");
    check(old.admin_socket != new.admin_socket, "admin_socket");
    check(old.admin_group != new.admin_group, "admin_group");
    check(old.isolation != new.isolation, "isolation");
    check(old.logging != new.logging, "logging");
    let (o, n) = (&old.limits, &new.limits);
    check(
        o.worker_memory_max != n.worker_memory_max,
        "limits.worker_memory_max",
    );
    check(
        o.worker_pids_max != n.worker_pids_max,
        "limits.worker_pids_max",
    );
    check(
        o.max_request_timeout != n.max_request_timeout,
        "limits.max_request_timeout",
    );
    check(o.build_timeout != n.build_timeout, "limits.build_timeout");
    v
}

/// `new` with the start-only settings of `old`.
pub fn effective_config(old: &GlobalConfig, new: &GlobalConfig) -> GlobalConfig {
    let mut c = new.clone();
    c.listen = old.listen;
    c.tls = old.tls.clone();
    c.endpoints_dir = old.endpoints_dir.clone();
    c.state_dir = old.state_dir.clone();
    c.tmp_dir = old.tmp_dir.clone();
    c.admin_socket = old.admin_socket.clone();
    c.admin_group = old.admin_group.clone();
    c.isolation = old.isolation.clone();
    c.logging = old.logging.clone();
    c.limits.worker_memory_max = old.limits.worker_memory_max;
    c.limits.worker_pids_max = old.limits.worker_pids_max;
    c.limits.max_request_timeout = old.limits.max_request_timeout;
    c.limits.build_timeout = old.limits.build_timeout;
    c
}

/// What a run does to one endpoint.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Remove,
    Fail(String),
    Unchanged,
    SettingsUpdated,
    Build { added: bool },
}

/// Decides what happens to an endpoint. `current` is what is registered now,
/// `desired` the HTTP settings from its (re-read) configuration and
/// `fingerprint` the image it would be built from now.
pub fn classify(
    current: Option<&EndpointInfo>,
    desired: Option<&EndpointInfo>,
    fingerprint: Result<&str, &str>,
) -> Action {
    let Some(desired) = desired else {
        return Action::Remove;
    };
    let fingerprint = match fingerprint {
        Ok(f) => f,
        Err(e) => return Action::Fail(e.to_string()),
    };
    let Some(current) = current else {
        return Action::Build { added: true };
    };
    // A different spawner needs a new pool image too; the built image on
    // disk is reused.
    let serving = current.error.is_none()
        && current.spawner == desired.spawner
        && current
            .image
            .as_ref()
            .is_some_and(|i| i.fingerprint == fingerprint);
    if !serving {
        return Action::Build { added: false };
    }
    let same_settings = current.auth == desired.auth
        && current.max_request_timeout == desired.max_request_timeout
        && current.floor == desired.floor;
    if same_settings {
        Action::Unchanged
    } else {
        Action::SettingsUpdated
    }
}

/// The HTTP-level settings of a discovered endpoint, or why it cannot serve.
fn desired_info(ep: &DiscoveredEndpoint, cfg: &GlobalConfig) -> Result<EndpointInfo, String> {
    let src = ep.outcome.as_ref().map_err(|p| p.join("; "))?;
    if let Some(auth) = &src.config.auth {
        crate::auth::validate_users(&auth.users).map_err(|e| format!("endpoint.toml: {e}"))?;
    }
    Ok(EndpointInfo {
        auth: src.config.auth.as_ref().map(|a| a.users.clone()),
        max_request_timeout: src
            .config
            .max_request_timeout
            .unwrap_or(cfg.limits.max_request_timeout),
        floor: src.config.floor,
        spawner: src.config.spawner.unwrap_or(cfg.pool.spawner),
        warnings: ep.warnings.clone(),
        ..EndpointInfo::default()
    })
}

pub struct Server {
    pub app: Arc<App<ExecSpawner>>,
    pub sandbox: Sandbox,
    pub config_path: PathBuf,
    cfg: Mutex<GlobalConfig>,
    running: tokio::sync::Mutex<()>,
}

impl Server {
    pub fn new(
        app: Arc<App<ExecSpawner>>,
        sandbox: Sandbox,
        config_path: PathBuf,
        cfg: GlobalConfig,
    ) -> Self {
        Server {
            app,
            sandbox,
            config_path,
            cfg: Mutex::new(cfg),
            running: tokio::sync::Mutex::new(()),
        }
    }

    pub fn config(&self) -> GlobalConfig {
        self.cfg.lock().expect("config lock").clone()
    }

    /// Registers every discovered endpoint as building, so that requests
    /// queue from the first moment, then builds them.
    pub async fn startup(&self, sink: &Sink) -> bool {
        let _guard = self.running.lock().await;
        let cfg = self.config();
        match discover_endpoints(&cfg.endpoints_dir) {
            Ok(d) => {
                for ep in &d.endpoints {
                    if let Ok(info) = desired_info(ep, &cfg) {
                        let floor = info.floor;
                        self.app.endpoint_building(&ep.name, info, floor);
                    }
                }
            }
            Err(e) => {
                sink.emit(Event::Error {
                    endpoint: None,
                    message: format!("endpoints directory: {e}"),
                });
            }
        }
        let ok = self.reconcile(&cfg, &[], sink, true).await;
        crate::notify::status(&self.summary());
        ok
    }

    /// One line on the state of all endpoints, for `systemctl status`.
    pub fn summary(&self) -> String {
        let endpoints = self.app.endpoints.read().expect("endpoints lock");
        let mut failed: Vec<&str> = Vec::new();
        let (mut ready, mut building) = (0, 0);
        for (name, info) in endpoints.iter() {
            if info.error.is_some() {
                failed.push(name);
            } else if info.image.is_some() {
                ready += 1;
            } else {
                building += 1;
            }
        }
        failed.sort();
        let mut s = format!("{ready} endpoint(s) ready");
        if building > 0 {
            s += &format!(", {building} building");
        }
        if !failed.is_empty() {
            s += &format!(", {} failed: {}", failed.len(), failed.join(", "));
        }
        s
    }

    /// Re-reads the configuration and brings `names` (all when empty) up to
    /// date. Returns whether everything succeeded.
    pub async fn reload(&self, names: &[String], sink: &Sink) -> bool {
        let guard = match self.running.try_lock() {
            Ok(g) => g,
            Err(_) => {
                sink.emit(Event::Waiting);
                self.running.lock().await
            }
        };
        sink.emit(Event::Started {
            endpoints: names.to_vec(),
        });
        let new = match GlobalConfig::load(&self.config_path) {
            Ok(c) => c,
            Err(e) => {
                sink.emit(Event::Error {
                    endpoint: None,
                    message: format!("the configuration was not reloaded: {e}"),
                });
                sink.emit(Event::Done {
                    ok: false,
                    ready: Vec::new(),
                    failed: Vec::new(),
                });
                return false;
            }
        };
        let old = self.config();
        let mut ok = true;
        let fixed = restart_only_changes(&old, &new);
        if !fixed.is_empty() {
            ok = false;
            sink.emit(Event::Error {
                endpoint: None,
                message: format!(
                    "changed settings that only take effect at a restart (keeping the old values): {}",
                    fixed.join(", ")
                ),
            });
        }
        let cfg = effective_config(&old, &new);
        self.apply_settings(&cfg);
        *self.cfg.lock().expect("config lock") = cfg.clone();
        let result = self.reconcile(&cfg, names, sink, ok).await;
        crate::notify::status(&self.summary());
        drop(guard);
        result
    }

    fn apply_settings(&self, cfg: &GlobalConfig) {
        let app = &self.app;
        app.pool.update_settings(|s| {
            s.pooled_memory_share = cfg.pool.pooled_memory_share;
            s.default_floor = cfg.pool.default_floor;
            s.ready_max_age = cfg.limits.ready_max_age;
            s.queue_wait_limit = cfg.limits.queue_wait_limit;
        });
        app.set_request_settings(RequestSettings::from_config(cfg));
        app.set_dumper(Dumper::from_config(cfg));
        // The default floor may have changed.
        let floors: Vec<(String, Option<u32>)> = app
            .endpoints
            .read()
            .expect("endpoints lock")
            .iter()
            .map(|(n, i)| (n.clone(), i.floor))
            .collect();
        for (name, floor) in floors {
            app.pool.set_floor(&name, floor);
        }
    }

    async fn reconcile(
        &self,
        cfg: &GlobalConfig,
        names: &[String],
        sink: &Sink,
        mut ok: bool,
    ) -> bool {
        let app = &self.app;
        let mut ready = Vec::new();
        let mut failed = Vec::new();
        let done = |ok: bool, ready: Vec<String>, failed: Vec<String>| {
            sink.emit(Event::Done { ok, ready, failed });
            ok
        };

        let discovery = match discover_endpoints(&cfg.endpoints_dir) {
            Ok(d) => d,
            Err(e) => {
                sink.emit(Event::Error {
                    endpoint: None,
                    message: format!("endpoints directory: {e}"),
                });
                return done(false, ready, failed);
            }
        };
        for s in &discovery.skipped {
            sink.emit(Event::Warning {
                endpoint: None,
                message: format!("skipped: {s}"),
            });
        }
        let registered: BTreeSet<String> = app
            .endpoints
            .read()
            .expect("endpoints lock")
            .keys()
            .cloned()
            .collect();
        let discovered: BTreeSet<String> =
            discovery.endpoints.iter().map(|e| e.name.clone()).collect();
        let targets: BTreeSet<String> = if names.is_empty() {
            registered.union(&discovered).cloned().collect()
        } else {
            let mut t = BTreeSet::new();
            for n in names {
                if registered.contains(n) || discovered.contains(n) {
                    t.insert(n.clone());
                } else {
                    ok = false;
                    sink.emit(Event::Error {
                        endpoint: None,
                        message: format!("no endpoint named '{n}'"),
                    });
                }
            }
            t
        };
        if targets.is_empty() {
            if names.is_empty() {
                sink.emit(Event::Warning {
                    endpoint: None,
                    message: format!("no endpoints found in {}", cfg.endpoints_dir.display()),
                });
            }
            return done(ok, ready, failed);
        }

        // Probe the binaries (cached) to know what each image would be.
        let (mut errors, mut warnings, mut installs) = (Vec::new(), Vec::new(), Vec::new());
        let builder = Builder::prepare(
            cfg,
            self.sandbox.clone(),
            &mut errors,
            &mut warnings,
            &mut installs,
        )
        .await;
        for i in &installs {
            tracing::debug!("found {i}");
        }
        for w in warnings {
            sink.emit(Event::Warning {
                endpoint: None,
                message: w,
            });
        }
        for e in &errors {
            ok = false;
            sink.emit(Event::Error {
                endpoint: None,
                message: e.clone(),
            });
        }

        // Decide everything first, so that no changed endpoint serves its
        // old image while others are being built.
        let mut to_build = Vec::new();
        for name in &targets {
            let ep = discovery.get(name);
            let desired = ep.map(|ep| desired_info(ep, cfg));
            let current = app.endpoint(name);
            let action = match (&desired, &builder) {
                (None, _) => Action::Remove,
                (Some(Err(e)), _) => Action::Fail(e.clone()),
                (Some(Ok(d)), Some(b)) => {
                    let src = ep
                        .and_then(|e| e.outcome.as_ref().ok())
                        .expect("valid endpoint");
                    let fp = b.fingerprint(src);
                    classify(
                        current.as_ref(),
                        Some(d),
                        fp.as_deref().map_err(String::as_str),
                    )
                }
                (Some(Ok(_)), None) => Action::Fail(format!("cannot build: {}", errors.join("; "))),
            };
            let warnings = ep.map(|e| e.warnings.clone()).unwrap_or_default();
            match action {
                Action::Remove => {
                    app.remove_endpoint(name);
                    sink.emit(Event::Endpoint {
                        name: name.clone(),
                        action: "removed".into(),
                    });
                }
                Action::Fail(error) => {
                    ok = false;
                    app.endpoint_failed(name, error.clone(), warnings);
                    failed.push(name.clone());
                    sink.emit(Event::Failed {
                        name: name.clone(),
                        error,
                        log: None,
                    });
                }
                Action::Unchanged => {
                    ready.push(name.clone());
                    sink.emit(Event::Endpoint {
                        name: name.clone(),
                        action: "unchanged".into(),
                    });
                }
                Action::SettingsUpdated => {
                    let d = desired.and_then(Result::ok).expect("valid");
                    app.update_endpoint(name, |e| {
                        e.auth = d.auth.clone();
                        e.max_request_timeout = d.max_request_timeout;
                        e.floor = d.floor;
                        e.warnings = d.warnings.clone();
                    });
                    app.pool.set_floor(name, d.floor);
                    ready.push(name.clone());
                    sink.emit(Event::Endpoint {
                        name: name.clone(),
                        action: "settings-updated".into(),
                    });
                }
                Action::Build { added } => {
                    let d = desired.and_then(Result::ok).expect("valid");
                    let floor = d.floor;
                    app.endpoint_building(name, d, floor);
                    let action = if added {
                        "added"
                    } else if current.as_ref().is_some_and(|c| c.image.is_some()) {
                        "rebuilding"
                    } else {
                        "building"
                    };
                    sink.emit(Event::Endpoint {
                        name: name.clone(),
                        action: action.into(),
                    });
                    to_build.push(ep.expect("discovered").clone());
                }
            }
        }

        // Build, max_concurrent_builds at a time.
        if let Some(builder) = builder.filter(|_| !to_build.is_empty()) {
            let builder = Arc::new(builder);
            let permits = Arc::new(Semaphore::new(cfg.limits.max_concurrent_builds as usize));
            let mut tasks = tokio::task::JoinSet::new();
            let default_spawner = cfg.pool.spawner;
            for ep in to_build {
                let (app, builder, permits, sink) =
                    (app.clone(), builder.clone(), permits.clone(), sink.clone());
                tasks.spawn(async move {
                    let _permit = permits.acquire_owned().await.expect("semaphore open");
                    let floor = ep.outcome.as_ref().ok().and_then(|s| s.config.floor);
                    let (report, manifest) = builder.build_endpoint(&ep, false).await;
                    for w in &report.warnings {
                        sink.emit(Event::Warning {
                            endpoint: Some(ep.name.clone()),
                            message: w.clone(),
                        });
                    }
                    match manifest {
                        Some(m) => {
                            sink.emit(Event::Ready {
                                name: ep.name.clone(),
                                status: report.status.to_string(),
                                maxima_version: m.maxima_version.to_string(),
                                lisp: m.lisp.to_string(),
                            });
                            let spawner = ep
                                .outcome
                                .as_ref()
                                .ok()
                                .and_then(|s| s.config.spawner)
                                .unwrap_or(default_spawner);
                            let mut info = ImageInfo::from(&m);
                            let image = app.pool.spawner().image(
                                &ep.name,
                                m,
                                spawner == mp_config::global::SpawnerKind::Fork,
                            );
                            info.spawner = image.spawner().to_string();
                            app.endpoint_ready(&ep.name, image, info, floor, report.warnings);
                            (ep.name, true)
                        }
                        None => {
                            let error = report.error.unwrap_or_else(|| "the build failed".into());
                            sink.emit(Event::Failed {
                                name: ep.name.clone(),
                                error: error.clone(),
                                log: report.log.clone(),
                            });
                            let shown = match &report.log {
                                Some(l) => format!("{error} (log: {l})"),
                                None => error,
                            };
                            app.endpoint_failed(&ep.name, shown, report.warnings);
                            (ep.name, false)
                        }
                    }
                });
            }
            while let Some(r) = tasks.join_next().await {
                match r {
                    Ok((name, true)) => ready.push(name),
                    Ok((name, false)) => {
                        ok = false;
                        failed.push(name);
                    }
                    Err(e) => {
                        ok = false;
                        sink.emit(Event::Error {
                            endpoint: None,
                            message: format!("a build task failed: {e}"),
                        });
                    }
                }
            }
        }
        ready.sort();
        failed.sort();
        done(ok, ready, failed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn info(fp: Option<&str>) -> EndpointInfo {
        EndpointInfo {
            max_request_timeout: Duration::from_secs(30),
            image: fp.map(|f| ImageInfo {
                maxima_version: "5.47.0".into(),
                lisp: "sbcl".into(),
                lisp_version: String::new(),
                stack_library_version: String::new(),
                libraries: Vec::new(),
                built_at_unix: 0,
                build_seconds: 0.0,
                fingerprint: f.into(),
                spawner: "exec".into(),
            }),
            ..EndpointInfo::default()
        }
    }

    #[test]
    fn classification() {
        let desired = info(None);
        assert_eq!(
            classify(Some(&info(Some("a"))), None, Ok("a")),
            Action::Remove
        );
        assert_eq!(
            classify(None, Some(&desired), Ok("a")),
            Action::Build { added: true }
        );
        assert_eq!(
            classify(Some(&info(Some("a"))), Some(&desired), Ok("a")),
            Action::Unchanged
        );
        assert_eq!(
            classify(Some(&info(Some("a"))), Some(&desired), Ok("b")),
            Action::Build { added: false },
            "a changed image"
        );
        assert_eq!(
            classify(Some(&info(None)), Some(&desired), Ok("a")),
            Action::Build { added: false },
            "building or never built"
        );
        let mut failed = info(Some("a"));
        failed.error = Some("broken".into());
        assert_eq!(
            classify(Some(&failed), Some(&desired), Ok("a")),
            Action::Build { added: false },
            "a failed endpoint is retried"
        );
        let mut other = desired.clone();
        other.spawner = match desired.spawner {
            mp_config::global::SpawnerKind::Fork => mp_config::global::SpawnerKind::Exec,
            mp_config::global::SpawnerKind::Exec => mp_config::global::SpawnerKind::Fork,
        };
        assert_eq!(
            classify(Some(&info(Some("a"))), Some(&other), Ok("a")),
            Action::Build { added: false },
            "another spawner needs a new pool image"
        );
        let mut floor = desired.clone();
        floor.floor = Some(5);
        assert_eq!(
            classify(Some(&info(Some("a"))), Some(&floor), Ok("a")),
            Action::SettingsUpdated
        );
        assert_eq!(
            classify(Some(&info(Some("a"))), Some(&desired), Err("no Maxima")),
            Action::Fail("no Maxima".into())
        );
    }

    #[test]
    fn restart_only_settings() {
        let old = GlobalConfig::default();
        let mut new = old.clone();
        new.pool.default_floor = 3;
        new.limits.queue_wait_limit = Duration::from_secs(5);
        assert!(restart_only_changes(&old, &new).is_empty());
        new.limits.build_timeout = Duration::from_secs(1);
        new.isolation.seccomp = false;
        new.listen = "127.0.0.1:9".parse().unwrap();
        assert_eq!(
            restart_only_changes(&old, &new),
            ["listen", "isolation", "limits.build_timeout"]
        );
        let eff = effective_config(&old, &new);
        assert_eq!(eff.pool.default_floor, 3);
        assert_eq!(eff.limits.queue_wait_limit, Duration::from_secs(5));
        assert_eq!(eff.limits.build_timeout, old.limits.build_timeout);
        assert!(eff.isolation.seccomp);
        assert_eq!(eff.listen, old.listen);
        assert!(restart_only_changes(&old, &eff).is_empty());
    }
}
