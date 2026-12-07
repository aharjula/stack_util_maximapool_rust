// SPDX-License-Identifier: GPL-3.0-or-later
//! The global configuration file, `maximapool.toml`.
//!
//! Every field has a default, so an empty file is a valid configuration that
//! serves the endpoints below `/etc/maximapool/endpoints` on
//! `127.0.0.1:8080` with every isolation layer enabled. Relative paths are
//! resolved against the directory containing the file. Unknown keys are
//! rejected, so that a misspelt setting is an error instead of silently
//! having no effect.
//!
//! The sections:
//!
//! * top level: `listen`, `[tls]`, `endpoints_dir`, `state_dir`, `tmp_dir`,
//!   `admin_socket`, `admin_group`, the `[[maxima]]` binaries and `gnuplot`;
//! * `[limits]`: request timeouts (default 3 s, at most 30 s), how long a
//!   request may wait for a worker (60 s), image build timeout and
//!   concurrency, per-worker memory (1 GiB) and process limits, how long
//!   a ready worker may wait (1 h), and the largest request body (2 MiB);
//! * `[pool]`: the share of memory for ready workers (half), the default
//!   floor of ready workers per endpoint (10) and the default spawner (fork,
//!   which falls back to exec for images not on SBCL). Pool
//!   sizes and the number of parallel startups are not configured: the
//!   server finds them itself;
//! * `[isolation]`: one switch per layer, and the worker uid range;
//! * `[logging]`: the level (a `tracing` filter, overridden by `RUST_LOG`)
//!   and the format (text or JSON);
//! * `[debug]`: opt-in dumps of failed requests.
//!
//! On reload, some settings only take effect at a restart; the server's
//! reload module lists them and reports an attempt to change them.

use crate::{ByteSize, ConfigError};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GlobalConfig {
    /// Address the HTTP server binds. Network exposure is an explicit opt-in.
    pub listen: SocketAddr,
    /// Optional TLS; most deployments terminate TLS in a reverse proxy.
    pub tls: Option<TlsConfig>,
    /// Directory whose subdirectories are the endpoints.
    pub endpoints_dir: PathBuf,
    /// Images, manifests, rewritten `.mac` files, calibration data, debug dumps.
    pub state_dir: PathBuf,
    /// Worker temporary directories; should be on tmpfs.
    pub tmp_dir: PathBuf,
    /// Unix socket used by `maximapool reload` and `maximapool status`.
    pub admin_socket: PathBuf,
    /// Group owning the admin socket (mode 0660). `None` keeps the server's group.
    pub admin_group: Option<String>,
    /// Maxima binaries. When empty, `maxima` from `PATH` is tried (with a warning).
    pub maxima: Vec<MaximaBinaryConfig>,
    /// gnuplot used for plots; a bare name is looked up in `PATH`. Replaces
    /// `GNUPLOT_CMD` from the endpoints' `maximalocal.mac`.
    pub gnuplot: String,
    pub limits: LimitsConfig,
    pub pool: PoolConfig,
    pub isolation: IsolationConfig,
    pub logging: LoggingConfig,
    pub debug: DebugConfig,
}

impl Default for GlobalConfig {
    fn default() -> Self {
        GlobalConfig {
            listen: SocketAddr::from(([127, 0, 0, 1], 8080)),
            tls: None,
            endpoints_dir: PathBuf::from("/etc/maximapool/endpoints"),
            state_dir: PathBuf::from("/var/lib/maximapool"),
            tmp_dir: PathBuf::from("/run/maximapool/tmp"),
            admin_socket: PathBuf::from("/run/maximapool/admin.sock"),
            admin_group: None,
            maxima: Vec::new(),
            gnuplot: "gnuplot".to_string(),
            limits: LimitsConfig::default(),
            pool: PoolConfig::default(),
            isolation: IsolationConfig::default(),
            logging: LoggingConfig::default(),
            debug: DebugConfig::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TlsConfig {
    pub cert: PathBuf,
    pub key: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MaximaBinaryConfig {
    /// Path to a `maxima` launcher script or binary.
    pub path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LimitsConfig {
    /// Used when a request carries no `timeout`.
    #[serde(with = "humantime_serde")]
    pub default_request_timeout: Duration,
    /// Requests asking for more are capped to this.
    #[serde(with = "humantime_serde")]
    pub max_request_timeout: Duration,
    /// How long a request may wait for a ready process before getting a 503.
    #[serde(with = "humantime_serde")]
    pub queue_wait_limit: Duration,
    #[serde(with = "humantime_serde")]
    pub build_timeout: Duration,
    pub max_concurrent_builds: u32,
    /// Hard memory cap of one worker (cgroup `memory.max`).
    pub worker_memory_max: ByteSize,
    /// cgroup `pids.max` of one worker.
    pub worker_pids_max: u32,
    /// Ready processes older than this are retired.
    #[serde(with = "humantime_serde")]
    pub ready_max_age: Duration,
    /// The largest evaluation request body accepted; larger ones get `413`.
    /// Real STACK requests stay well below the default of 2 MiB, so anything
    /// much larger is more likely an attempt to tie up the server.
    pub max_request_body: ByteSize,
}

impl Default for LimitsConfig {
    fn default() -> Self {
        LimitsConfig {
            default_request_timeout: Duration::from_secs(3),
            max_request_timeout: Duration::from_secs(30),
            queue_wait_limit: Duration::from_secs(60),
            build_timeout: Duration::from_secs(300),
            max_concurrent_builds: 2,
            worker_memory_max: ByteSize::gib(1),
            worker_pids_max: 64,
            ready_max_age: Duration::from_secs(3600),
            max_request_body: ByteSize::mib(2),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PoolConfig {
    /// Share of available memory that ready + starting processes may use.
    pub pooled_memory_share: f64,
    /// Minimum number of ready processes per endpoint, unless overridden.
    pub default_floor: u32,
    /// How workers are started, unless an endpoint says otherwise.
    pub spawner: SpawnerKind,
}

impl Default for PoolConfig {
    fn default() -> Self {
        PoolConfig {
            pooled_memory_share: 0.5,
            default_floor: 10,
            spawner: SpawnerKind::Fork,
        }
    }
}

/// How workers are started: see the `mp-pool` crate's `exec` and `fork` modules.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SpawnerKind {
    /// Each worker is a fresh exec of the endpoint's image.
    Exec,
    /// Workers are forked from a mother process running the image: faster
    /// startup and far less memory per worker. SBCL images only; others use
    /// exec. The default.
    #[default]
    Fork,
}

impl std::fmt::Display for SpawnerKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            SpawnerKind::Exec => "exec",
            SpawnerKind::Fork => "fork",
        })
    }
}

/// Each isolation layer can be switched off, e.g. for unprivileged containers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct IsolationConfig {
    /// Range of uids handed out to live workers, one uid per worker.
    /// Default 1900000000-1900000999: in a range that neither distributions
    /// (users, subuids for rootless containers) nor systemd (DynamicUser,
    /// homed, nspawn) allocate from. The uids must belong to nothing else:
    /// cleanup kills every process of a worker uid. Uids are handed out in
    /// rotation, so a large range keeps a given uid from reappearing in the
    /// logs too soon.
    pub uid_range: UidRange,
    pub separate_uids: bool,
    pub mount_namespace: bool,
    pub pid_namespace: bool,
    pub ipc_namespace: bool,
    pub uts_namespace: bool,
    pub net_namespace: bool,
    pub seccomp: bool,
    pub no_new_privs: bool,
    pub rlimits: bool,
    pub cgroups: bool,
}

impl Default for IsolationConfig {
    fn default() -> Self {
        IsolationConfig {
            uid_range: UidRange::default(),
            separate_uids: true,
            mount_namespace: true,
            pid_namespace: true,
            ipc_namespace: true,
            uts_namespace: true,
            net_namespace: true,
            seccomp: true,
            no_new_privs: true,
            rlimits: true,
            cgroups: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UidRange {
    pub first: u32,
    pub count: u32,
}

impl Default for UidRange {
    fn default() -> Self {
        UidRange {
            first: 1_900_000_000,
            count: 1000,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    Text,
    Json,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LoggingConfig {
    pub format: LogFormat,
    /// A `tracing` filter directive, e.g. `info` or `mp_pool=debug,info`.
    pub level: String,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        LoggingConfig {
            format: LogFormat::Text,
            level: "info".to_string(),
        }
    }
}

/// Opt-in dumping of failed or timed-out requests. Inputs contain student
/// answers, so this is off by default and has retention limits.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DebugConfig {
    pub dump_failed_requests: bool,
    pub dump_max_count: u32,
    #[serde(with = "humantime_serde")]
    pub dump_max_age: Duration,
}

impl Default for DebugConfig {
    fn default() -> Self {
        DebugConfig {
            dump_failed_requests: false,
            dump_max_count: 100,
            dump_max_age: Duration::from_secs(7 * 24 * 3600),
        }
    }
}

impl GlobalConfig {
    /// Reads, parses, resolves relative paths and validates a config file.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        // Relative paths are resolved against the file's directory, made
        // absolute: builds and workers run with other working directories.
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let base = std::path::absolute(parent).map_err(|source| ConfigError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        Self::from_toml_str(&text, &base).map_err(|e| e.with_path(path))
    }

    /// Parses a config from text. Relative paths are resolved against `base_dir`.
    pub fn from_toml_str(text: &str, base_dir: &Path) -> Result<Self, ConfigError> {
        let mut cfg: GlobalConfig = toml::from_str(text).map_err(|source| ConfigError::Parse {
            path: PathBuf::new(),
            source,
        })?;
        cfg.resolve_paths(base_dir);
        cfg.validate()?;
        Ok(cfg)
    }

    fn resolve_paths(&mut self, base: &Path) {
        let fix = |p: &mut PathBuf| {
            if p.is_relative() {
                *p = base.join(&*p);
            }
        };
        fix(&mut self.endpoints_dir);
        fix(&mut self.state_dir);
        fix(&mut self.tmp_dir);
        fix(&mut self.admin_socket);
        if let Some(tls) = &mut self.tls {
            fix(&mut tls.cert);
            fix(&mut tls.key);
        }
        // A bare name such as "maxima" is a PATH lookup, not a relative path.
        for m in &mut self.maxima {
            if m.path.components().count() > 1 {
                fix(&mut m.path);
            }
        }
    }

    fn validate(&self) -> Result<(), ConfigError> {
        let invalid = |message: String| ConfigError::Invalid {
            path: PathBuf::new(),
            message,
        };
        let share = self.pool.pooled_memory_share;
        if !(share > 0.0 && share < 1.0) {
            return Err(invalid(format!(
                "pool.pooled_memory_share must be between 0 and 1 (exclusive), got {share}"
            )));
        }
        if self.gnuplot.trim().is_empty() {
            return Err(invalid("gnuplot must not be empty".into()));
        }
        if self.pool.default_floor == 0 {
            return Err(invalid("pool.default_floor must be at least 1".into()));
        }
        let l = &self.limits;
        if l.default_request_timeout.is_zero() || l.max_request_timeout.is_zero() {
            return Err(invalid("request timeouts must be greater than zero".into()));
        }
        if l.default_request_timeout > l.max_request_timeout {
            return Err(invalid(
                "limits.default_request_timeout exceeds limits.max_request_timeout".into(),
            ));
        }
        if l.max_concurrent_builds == 0 {
            return Err(invalid(
                "limits.max_concurrent_builds must be at least 1".into(),
            ));
        }
        if l.worker_memory_max < ByteSize::mib(64) {
            return Err(invalid(format!(
                "limits.worker_memory_max {} is too small for any Maxima (minimum 64MiB)",
                l.worker_memory_max
            )));
        }
        let r = self.isolation.uid_range;
        if self.isolation.separate_uids {
            if r.count == 0 {
                return Err(invalid(
                    "isolation.uid_range.count must be at least 1".into(),
                ));
            }
            if r.first == 0 {
                return Err(invalid("isolation.uid_range must not include uid 0".into()));
            }
            if r.first.checked_add(r.count).is_none() {
                return Err(invalid(
                    "isolation.uid_range overflows the uid space".into(),
                ));
            }
        }
        if self
            .tls
            .as_ref()
            .is_some_and(|tls| tls.cert.as_os_str().is_empty() || tls.key.as_os_str().is_empty())
        {
            return Err(invalid("tls.cert and tls.key must both be set".into()));
        }
        Ok(())
    }
}

impl ConfigError {
    fn with_path(self, p: &Path) -> Self {
        match self {
            ConfigError::Parse { source, .. } => ConfigError::Parse {
                path: p.to_path_buf(),
                source,
            },
            ConfigError::Invalid { message, .. } => ConfigError::Invalid {
                path: p.to_path_buf(),
                message,
            },
            other => other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_file_gives_defaults() {
        let cfg = GlobalConfig::from_toml_str("", Path::new("/etc/maximapool")).unwrap();
        assert_eq!(cfg, GlobalConfig::default());
    }

    #[test]
    fn full_file() {
        let text = r#"
            listen = "0.0.0.0:9090"
            endpoints_dir = "endpoints"
            state_dir = "/srv/state"
            admin_group = "mpadmin"

            [tls]
            cert = "tls/cert.pem"
            key = "tls/key.pem"

            [[maxima]]
            path = "/opt/maxima-5.47/bin/maxima"
            [[maxima]]
            path = "maxima"

            [limits]
            queue_wait_limit = "2m"
            worker_memory_max = "768MiB"

            [pool]
            default_floor = 4

            [isolation]
            uid_range = { first = 70000, count = 32 }
            net_namespace = false

            [logging]
            format = "json"
        "#;
        let cfg = GlobalConfig::from_toml_str(text, Path::new("/etc/mp")).unwrap();
        assert_eq!(cfg.listen.port(), 9090);
        assert_eq!(cfg.endpoints_dir, PathBuf::from("/etc/mp/endpoints"));
        assert_eq!(cfg.state_dir, PathBuf::from("/srv/state"));
        assert_eq!(cfg.tls.unwrap().cert, PathBuf::from("/etc/mp/tls/cert.pem"));
        assert_eq!(cfg.maxima[1].path, PathBuf::from("maxima"));
        assert_eq!(cfg.limits.queue_wait_limit, Duration::from_secs(120));
        assert_eq!(cfg.limits.worker_memory_max, ByteSize::mib(768));
        assert_eq!(cfg.limits.max_request_timeout, Duration::from_secs(30));
        assert_eq!(cfg.pool.default_floor, 4);
        assert_eq!(cfg.isolation.uid_range.first, 70000);
        assert!(!cfg.isolation.net_namespace && cfg.isolation.seccomp);
        assert_eq!(cfg.logging.format, LogFormat::Json);
    }

    #[test]
    fn rejects_unknown_keys() {
        let err = GlobalConfig::from_toml_str("[limits]\nqueue_wait = \"1s\"", Path::new("/"));
        assert!(matches!(err, Err(ConfigError::Parse { .. })));
    }

    #[test]
    fn rejects_bad_values() {
        for text in [
            "[pool]\npooled_memory_share = 1.0",
            "[pool]\ndefault_floor = 0",
            "[limits]\ndefault_request_timeout = \"40s\"",
            "[limits]\nworker_memory_max = \"1MiB\"",
            "[isolation]\nuid_range = { first = 0, count = 10 }",
        ] {
            let r = GlobalConfig::from_toml_str(text, Path::new("/"));
            assert!(matches!(r, Err(ConfigError::Invalid { .. })), "{text}");
        }
    }

    #[test]
    fn load_reports_path() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("maximapool.toml");
        std::fs::write(&p, "[pool]\ndefault_floor = 0").unwrap();
        let msg = GlobalConfig::load(&p).unwrap_err().to_string();
        assert!(msg.contains("maximapool.toml"), "{msg}");
    }
}

#[cfg(test)]
mod load_tests {
    use super::*;

    #[test]
    fn relative_paths_become_absolute_even_for_a_bare_file_name() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("mp.toml"), "state_dir = \"state\"\n").unwrap();
        let old = std::env::current_dir().unwrap();
        std::env::set_current_dir(dir.path()).unwrap();
        let cfg = GlobalConfig::load(Path::new("mp.toml"));
        std::env::set_current_dir(old).unwrap();
        let cfg = cfg.unwrap();
        assert!(cfg.state_dir.is_absolute(), "{}", cfg.state_dir.display());
        assert!(cfg.state_dir.ends_with("state"));
    }
}
