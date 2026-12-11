// SPDX-License-Identifier: GPL-3.0-or-later
//! The packaged example `endpoint.toml` loads, as shipped (every setting
//! commented out: the defaults) and with every sample setting switched on,
//! through the same loader and validation the server uses.

use mp_config::Lisp;
use mp_config::endpoint::EndpointConfig;
use mp_config::global::SpawnerKind;
use std::time::Duration;

const EXAMPLE: &str = include_str!("../../../packaging/endpoint.example.toml");

/// The example with every `# key = value` and `# [section]` line
/// uncommented.
fn uncommented() -> String {
    EXAMPLE
        .lines()
        .map(|l| match l.strip_prefix("# ") {
            Some(rest)
                if rest.starts_with('[')
                    || rest.split_once(" = ").is_some_and(|(k, _)| {
                        k.chars().all(|c| c.is_ascii_lowercase() || c == '_')
                    }) =>
            {
                rest
            }
            _ => l,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn load(text: &str) -> EndpointConfig {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("endpoint.toml"), text).unwrap();
    EndpointConfig::load_from_dir(dir.path()).unwrap()
}

#[test]
fn the_example_as_shipped_is_the_default() {
    assert_eq!(load(EXAMPLE), EndpointConfig::default());
}

#[test]
fn every_sample_setting_loads() {
    let cfg = load(&uncommented());
    assert_eq!(cfg.maxima_version.as_deref(), Some("5.47.0"));
    assert_eq!(cfg.lisp, Some(Lisp::Sbcl));
    assert_eq!(
        cfg.maxima_libraries.as_deref(),
        Some(&["stats", "distrib", "descriptive", "simplex"].map(String::from)[..])
    );
    assert_eq!(cfg.gnuplot.as_deref(), Some("/usr/bin/gnuplot"));
    assert_eq!(cfg.spawner, Some(SpawnerKind::Fork));
    assert_eq!(cfg.floor, Some(4));
    assert_eq!(cfg.max_request_timeout, Some(Duration::from_secs(20)));
    let users = &cfg.auth.expect("[auth.users]").users;
    assert!(users["stack"].starts_with("$2y$"));
}
