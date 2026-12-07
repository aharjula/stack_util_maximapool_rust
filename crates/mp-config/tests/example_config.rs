// SPDX-License-Identifier: GPL-3.0-or-later
//! The packaged example configuration parses, as shipped and with every
//! commented-out sample setting switched on, and the samples land where
//! they are meant to (a top-level key after a commented-out section would
//! end up inside that section once it is uncommented).

use mp_config::GlobalConfig;
use std::path::Path;

const EXAMPLE: &str = include_str!("../../../packaging/maximapool.example.toml");

/// The example with every `# key = value`, `# [section]` and
/// `# [[array]]` line uncommented.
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

#[test]
fn the_example_parses_as_shipped() {
    let cfg = GlobalConfig::from_toml_str(EXAMPLE, Path::new("/etc/maximapool")).unwrap();
    assert_eq!(cfg.gnuplot, "gnuplot");
    assert!(cfg.tls.is_none());
}

#[test]
fn the_example_parses_with_every_sample_switched_on() {
    let text = uncommented();
    assert!(text.contains("\n[[maxima]]\n"), "{text}");
    let cfg = GlobalConfig::from_toml_str(&text, Path::new("/etc/maximapool"))
        .unwrap_or_else(|e| panic!("{e}\n{text}"));
    assert_eq!(cfg.gnuplot, "gnuplot");
    assert!(cfg.tls.is_some());
    assert_eq!(cfg.admin_group.as_deref(), Some("maximapool-admin"));
}
