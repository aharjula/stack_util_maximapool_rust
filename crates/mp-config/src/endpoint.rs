// SPDX-License-Identifier: GPL-3.0-or-later
//! The optional per-endpoint `endpoint.toml`.
//!
//! An endpoint needs no configuration of its own: by default it uses the
//! highest Maxima version that is both installed and supported by its STACK,
//! on the preferred Lisp, loads STACK's default Maxima libraries and has no
//! authentication. `endpoint.toml` can change that:
//!
//! ```toml
//! maxima_version = "5.47.0"      # pin a version
//! lisp = "sbcl"                  # pin a Lisp
//! maxima_libraries = ["stats", "distrib", "descriptive", "simplex"]
//! gnuplot = "/usr/bin/gnuplot"
//! floor = 4                      # ready workers kept even when idle
//! max_request_timeout = "20s"
//! spawner = "fork"               # or "exec"
//!
//! [auth.users]
//! stack = "$argon2id$v=19$..."   # HTTP Basic, argon2 or bcrypt hashes
//! ```
//!
//! Unknown keys are rejected. Authentication, the timeout cap and the floor
//! apply at a reload without rebuilding anything; the other settings change
//! what the image is built from.

use crate::{ConfigError, Lisp};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

pub const ENDPOINT_CONFIG_FILE: &str = "endpoint.toml";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EndpointConfig {
    /// Pin a Maxima version, e.g. "5.47.0", instead of the highest supported.
    pub maxima_version: Option<String>,
    /// Pin a Lisp instead of preferring SBCL > CLISP > GCL.
    pub lisp: Option<Lisp>,
    /// Maxima libraries to load (e.g. `["stats", "distrib"]`). When absent,
    /// STACK's defaults are loaded (stats, distrib, descriptive, simplex),
    /// whatever `maximalocal.mac` loads.
    pub maxima_libraries: Option<Vec<String>>,
    /// gnuplot for this endpoint, overriding the global `gnuplot`; a bare
    /// name is looked up in `PATH`.
    pub gnuplot: Option<String>,
    /// Minimum ready processes for this endpoint; overrides `pool.default_floor`.
    pub floor: Option<u32>,
    /// Overrides `limits.max_request_timeout` for this endpoint.
    #[serde(with = "humantime_serde", skip_serializing_if = "Option::is_none")]
    pub max_request_timeout: Option<Duration>,
    /// HTTP Basic auth. Absent means no auth.
    pub auth: Option<AuthConfig>,
    /// Overrides `pool.spawner` for this endpoint.
    pub spawner: Option<crate::global::SpawnerKind>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthConfig {
    /// Username to password hash (argon2 `$argon2...` or bcrypt `$2b$...`).
    pub users: BTreeMap<String, String>,
}

impl EndpointConfig {
    /// Loads `endpoint.toml` from an endpoint directory; a missing file gives
    /// the default configuration.
    pub fn load_from_dir(dir: &Path) -> Result<Self, ConfigError> {
        let path = dir.join(ENDPOINT_CONFIG_FILE);
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(source) => return Err(ConfigError::Io { path, source }),
        };
        let cfg: EndpointConfig = toml::from_str(&text).map_err(|source| ConfigError::Parse {
            path: path.clone(),
            source,
        })?;
        cfg.validate()
            .map_err(|message| ConfigError::Invalid { path, message })?;
        Ok(cfg)
    }

    fn validate(&self) -> Result<(), String> {
        if let Some(v) = self.maxima_version.as_ref().filter(|v| !is_version_like(v)) {
            return Err(format!("maxima_version '{v}' is not of the form 5.47.0"));
        }
        for lib in self.maxima_libraries.iter().flatten() {
            if lib.is_empty() || !lib.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                return Err(format!("maxima_libraries: '{lib}' is not a library name"));
            }
        }
        if self.gnuplot.as_ref().is_some_and(|g| g.trim().is_empty()) {
            return Err("gnuplot must not be empty".into());
        }
        if self.floor == Some(0) {
            return Err("floor must be at least 1".into());
        }
        if self.max_request_timeout.is_some_and(|d| d.is_zero()) {
            return Err("max_request_timeout must be greater than zero".into());
        }
        if let Some(auth) = &self.auth {
            if auth.users.is_empty() {
                return Err("[auth] is present but has no users".into());
            }
            for (user, hash) in &auth.users {
                if user.is_empty() || user.contains(':') {
                    return Err(format!("invalid auth username '{user}'"));
                }
                if !is_supported_hash(hash) {
                    return Err(format!(
                        "password for '{user}' must be an argon2 ($argon2...) or bcrypt ($2b$...) hash, not plaintext"
                    ));
                }
            }
        }
        Ok(())
    }
}

fn is_version_like(v: &str) -> bool {
    let parts: Vec<&str> = v.split('.').collect();
    (2..=3).contains(&parts.len())
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

fn is_supported_hash(h: &str) -> bool {
    [
        "$argon2i$",
        "$argon2d$",
        "$argon2id$",
        "$2a$",
        "$2b$",
        "$2y$",
    ]
    .iter()
    .any(|prefix| h.starts_with(prefix))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(text: &str) -> Result<EndpointConfig, ConfigError> {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(ENDPOINT_CONFIG_FILE), text).unwrap();
        EndpointConfig::load_from_dir(dir.path())
    }

    #[test]
    fn missing_file_is_default() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            EndpointConfig::load_from_dir(dir.path()).unwrap(),
            EndpointConfig::default()
        );
    }

    #[test]
    fn full() {
        let cfg = load(
            r#"
            maxima_version = "5.47.0"
            lisp = "sbcl"
            floor = 3
            maxima_libraries = ["stats", "distrib"]
            gnuplot = "/opt/gnuplot-6/bin/gnuplot"
            max_request_timeout = "10s"
            [auth.users]
            stack = "$argon2id$v=19$m=19456,t=2,p=1$c2FsdA$aGFzaA"
            "#,
        )
        .unwrap();
        assert_eq!(cfg.maxima_version.as_deref(), Some("5.47.0"));
        assert_eq!(cfg.lisp, Some(Lisp::Sbcl));
        assert_eq!(cfg.floor, Some(3));
        assert_eq!(cfg.gnuplot.as_deref(), Some("/opt/gnuplot-6/bin/gnuplot"));
        assert_eq!(cfg.max_request_timeout, Some(Duration::from_secs(10)));
        assert_eq!(cfg.auth.unwrap().users.len(), 1);
    }

    #[test]
    fn rejects() {
        for text in [
            "maxima_version = \"latest\"",
            "lisp = \"ecl\"",
            "floor = 0",
            "gnuplot = \" \"",
            "maxima_libraries = [\"../x\"]",
            "[auth.users]\nstack = \"secret\"",
            "[auth]\nusers = {}",
            "unknown = 1",
        ] {
            assert!(load(text).is_err(), "{text}");
        }
    }
}
