// SPDX-License-Identifier: GPL-3.0-or-later
//! Scanning the endpoints directory.
//!
//! Each subdirectory with a valid name becomes an endpoint, served at
//! `/<name>/`. Names may use letters, digits, `.`, `_` and `-`; `metrics`,
//! `healthz`, `readyz` and `static` are reserved. Expected layout:
//!
//! ```text
//! <name>/
//!     stack/settings.php
//!     stack/stack/maxima/stackmaxima.mac
//!     stack/stack/cas/installhelper.class.php     \ what maximalocal.mac is
//!     stack/stack/cas/casstring.units.class.php   / generated from
//!     maximalocal.mac        (optional; alias: stackmaxima.mac, with a warning)
//!     endpoint.toml          (optional)
//! ```
//!
//! `stack/` is the `qtype_stack` directory of the STACK version the endpoint
//! serves, as a copy or a symbolic link. Without a supplied
//! `maximalocal.mac`, the file is generated from that STACK version's own
//! sources ([`Maximalocal::Generated`]); a supplied file is used as it is. An endpoint with a valid name but
//! broken contents is still reported, with its problems, so that the server
//! can answer its requests with a `500` and show the problems on its status
//! page instead of answering `404`.

use crate::ConfigError;
use crate::endpoint::EndpointConfig;
use crate::name::validate_endpoint_name;
use std::path::{Path, PathBuf};

pub const MAXIMALOCAL_FILE: &str = "maximalocal.mac";
pub const MAXIMALOCAL_ALIAS: &str = "stackmaxima.mac";
pub const SETTINGS_PHP: &str = "stack/settings.php";
pub const STACK_MAXIMA_DIR: &str = "stack/stack/maxima";
/// STACK's PHP that writes `maximalocal.mac`; with [`STACK_UNITS_PHP`], what
/// the file is generated from when it is not supplied.
pub const STACK_INSTALLHELPER_PHP: &str = "stack/stack/cas/installhelper.class.php";
/// STACK's unit definitions.
pub const STACK_UNITS_PHP: &str = "stack/stack/cas/casstring.units.class.php";
pub const STACK_MAXIMA_LIBRARY: &str = "stackmaxima.mac";

/// Where an endpoint's `maximalocal.mac` comes from.
#[derive(Debug, Clone, PartialEq)]
pub enum Maximalocal {
    /// The file supplied in the endpoint directory (or its alias).
    File(PathBuf),
    /// Generated from the STACK sources: the PHP that writes the file
    /// (`installhelper.class.php`) and the unit definitions
    /// (`casstring.units.class.php`).
    Generated {
        /// `stack/stack/cas/installhelper.class.php`.
        installhelper: PathBuf,
        /// `stack/stack/cas/casstring.units.class.php`.
        units: PathBuf,
    },
}

/// The inputs of one endpoint, all checked to exist.
#[derive(Debug, Clone, PartialEq)]
pub struct EndpointSource {
    pub name: String,
    pub dir: PathBuf,
    /// The supplied `maximalocal.mac`, or what to generate it from.
    pub maximalocal: Maximalocal,
    pub settings_php: PathBuf,
    /// `stack/stack/maxima`, the STACK Maxima library.
    pub stack_maxima_dir: PathBuf,
    pub config: EndpointConfig,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DiscoveredEndpoint {
    pub name: String,
    pub dir: PathBuf,
    /// The checked sources, or every problem found.
    pub outcome: Result<EndpointSource, Vec<String>>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Discovery {
    /// Sorted by name.
    pub endpoints: Vec<DiscoveredEndpoint>,
    /// Directory entries that were skipped, with the reason.
    pub skipped: Vec<String>,
}

impl Discovery {
    pub fn get(&self, name: &str) -> Option<&DiscoveredEndpoint> {
        self.endpoints.iter().find(|e| e.name == name)
    }
}

/// Scans `endpoints_dir`. Fails only if the directory itself cannot be read.
pub fn discover_endpoints(endpoints_dir: &Path) -> Result<Discovery, ConfigError> {
    let io_err = |source| ConfigError::Io {
        path: endpoints_dir.to_path_buf(),
        source,
    };
    let mut discovery = Discovery::default();
    for entry in std::fs::read_dir(endpoints_dir).map_err(io_err)? {
        let entry = entry.map_err(io_err)?;
        let path = entry.path();
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            discovery
                .skipped
                .push(format!("{}: name is not valid UTF-8", path.display()));
            continue;
        };
        if name.starts_with('.') {
            continue; // hidden entries: editor files, .git, ...
        }
        // Follow symlinks: endpoints may be links to shared STACK checkouts.
        if !path.is_dir() {
            continue;
        }
        if let Err(e) = validate_endpoint_name(&name) {
            discovery.skipped.push(format!("{}: {e}", path.display()));
            continue;
        }
        discovery.endpoints.push(inspect_endpoint(name, path));
    }
    discovery.endpoints.sort_by(|a, b| a.name.cmp(&b.name));
    discovery.skipped.sort();
    Ok(discovery)
}

fn inspect_endpoint(name: String, dir: PathBuf) -> DiscoveredEndpoint {
    let mut problems = Vec::new();
    let mut warnings = Vec::new();

    let primary = dir.join(MAXIMALOCAL_FILE);
    let alias = dir.join(MAXIMALOCAL_ALIAS);
    let maximalocal = match (primary.is_file(), alias.is_file()) {
        (true, true) => {
            warnings.push(format!(
                "both {MAXIMALOCAL_FILE} and {MAXIMALOCAL_ALIAS} exist; using {MAXIMALOCAL_FILE} and ignoring {MAXIMALOCAL_ALIAS}"
            ));
            Some(primary)
        }
        (true, false) => Some(primary),
        (false, true) => {
            warnings.push(format!(
                "using {MAXIMALOCAL_ALIAS} as {MAXIMALOCAL_FILE}; the file copied from STACK's healthcheck page is maximalocal.mac, please rename it"
            ));
            Some(alias)
        }
        (false, false) => None,
    };
    // Without a supplied file, it is generated from the STACK sources.
    let maximalocal = match maximalocal {
        Some(p) => Some(Maximalocal::File(p)),
        None => {
            let installhelper = dir.join(STACK_INSTALLHELPER_PHP);
            let units = dir.join(STACK_UNITS_PHP);
            let missing: Vec<&str> = [
                (STACK_INSTALLHELPER_PHP, &installhelper),
                (STACK_UNITS_PHP, &units),
            ]
            .iter()
            .filter(|(_, p)| !p.is_file())
            .map(|(n, _)| *n)
            .collect();
            if missing.is_empty() {
                Some(Maximalocal::Generated {
                    installhelper,
                    units,
                })
            } else {
                problems.push(format!(
                    "missing {MAXIMALOCAL_FILE}, which cannot be generated without {}                      (supply the file from STACK's healthcheck page, or the complete STACK sources)",
                    missing.join(" and ")
                ));
                None
            }
        }
    };

    let settings_php = dir.join(SETTINGS_PHP);
    if !settings_php.is_file() {
        problems.push(format!(
            "missing {SETTINGS_PHP} (place the STACK source tree in '{}/stack')",
            dir.display()
        ));
    }

    let stack_maxima_dir = dir.join(STACK_MAXIMA_DIR);
    if !stack_maxima_dir.is_dir() {
        problems.push(format!("missing directory {STACK_MAXIMA_DIR}"));
    } else if !stack_maxima_dir.join(STACK_MAXIMA_LIBRARY).is_file() {
        problems.push(format!("missing {STACK_MAXIMA_DIR}/{STACK_MAXIMA_LIBRARY}"));
    }

    let config = match EndpointConfig::load_from_dir(&dir) {
        Ok(c) => Some(c),
        Err(e) => {
            problems.push(e.to_string());
            None
        }
    };

    let outcome = match (problems.is_empty(), maximalocal, config) {
        (true, Some(maximalocal), Some(config)) => Ok(EndpointSource {
            name: name.clone(),
            dir: dir.clone(),
            maximalocal,
            settings_php,
            stack_maxima_dir,
            config,
        }),
        _ => Err(problems),
    };
    DiscoveredEndpoint {
        name,
        dir,
        outcome,
        warnings,
    }
}
