// SPDX-License-Identifier: GPL-3.0-or-later
//! Which Maxima binaries to use.
//!
//! If `maximapool.toml` lists binaries (`[[maxima]] path = ...`), exactly
//! those are used, and no default is looked for. If it lists none, a warning
//! is logged and `maxima` from the server's `PATH` is tried; not finding one
//! is an error. Whether a binary suits a given endpoint is only known once it
//! has been asked which versions and Lisps it offers, which the `mp-maxima`
//! crate does: a binary whose versions the endpoint's STACK does not support,
//! or that offers only unsupported Lisps, fails that endpoint like a failed
//! build.

use crate::global::GlobalConfig;
use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MaximaBinaries {
    /// Binaries listed in the global config. Entries that could not be
    /// resolved are reported separately as errors.
    Configured(Vec<PathBuf>),
    /// None configured; this one was found in `PATH`.
    DefaultFromPath(PathBuf),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BinaryResolution {
    /// `None` when nothing usable was found.
    pub binaries: Option<MaximaBinaries>,
    pub warnings: Vec<String>,
    pub errors: Vec<String>,
}

impl MaximaBinaries {
    pub fn paths(&self) -> &[PathBuf] {
        match self {
            MaximaBinaries::Configured(v) => v,
            MaximaBinaries::DefaultFromPath(p) => std::slice::from_ref(p),
        }
    }
}

/// Resolves the configured binaries against the current `PATH`.
pub fn resolve_maxima_binaries(cfg: &GlobalConfig) -> BinaryResolution {
    resolve_with_path(cfg, std::env::var_os("PATH").as_deref())
}

/// As [`resolve_maxima_binaries`] with an explicit `PATH` value (for tests).
pub fn resolve_with_path(cfg: &GlobalConfig, path_var: Option<&OsStr>) -> BinaryResolution {
    let mut res = BinaryResolution::default();
    if cfg.maxima.is_empty() {
        res.warnings.push(
            "no Maxima binaries are configured; trying the default 'maxima' from PATH".into(),
        );
        match find_in_path("maxima", path_var) {
            Some(p) => res.binaries = Some(MaximaBinaries::DefaultFromPath(p)),
            None => res
                .errors
                .push("no Maxima binaries are configured and no 'maxima' was found in PATH".into()),
        }
        return res;
    }

    let mut found = Vec::new();
    for m in &cfg.maxima {
        let resolved = if m.path.components().count() == 1 && !m.path.is_absolute() {
            find_in_path(&m.path.to_string_lossy(), path_var)
        } else if is_executable(&m.path) {
            Some(m.path.clone())
        } else {
            None
        };
        match resolved {
            Some(p) if found.contains(&p) => res.warnings.push(format!(
                "Maxima binary {} is listed more than once",
                p.display()
            )),
            Some(p) => found.push(p),
            None => res.errors.push(format!(
                "configured Maxima binary {} does not exist or is not executable",
                m.path.display()
            )),
        }
    }
    if !found.is_empty() {
        res.binaries = Some(MaximaBinaries::Configured(found));
    }
    res
}

/// Finds an executable `name` in the directories of `path_var`.
pub fn find_in_path(name: &str, path_var: Option<&OsStr>) -> Option<PathBuf> {
    std::env::split_paths(path_var?)
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| dir.join(name))
        .find(|p| is_executable(p))
}

fn is_executable(p: &Path) -> bool {
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::global::MaximaBinaryConfig;
    use std::fs;

    fn exe(dir: &Path, name: &str) -> PathBuf {
        let p = dir.join(name);
        fs::write(&p, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    #[test]
    fn default_from_path_with_warning() {
        let d = tempfile::tempdir().unwrap();
        let empty = tempfile::tempdir().unwrap();
        let m = exe(d.path(), "maxima");
        let path = std::env::join_paths([empty.path(), d.path()]).unwrap();
        let r = resolve_with_path(&GlobalConfig::default(), Some(&path));
        assert_eq!(r.binaries, Some(MaximaBinaries::DefaultFromPath(m)));
        assert_eq!(r.warnings.len(), 1);
        assert!(r.errors.is_empty());
    }

    #[test]
    fn default_missing_is_error() {
        let d = tempfile::tempdir().unwrap();
        // Present but not executable does not count.
        fs::write(d.path().join("maxima"), "").unwrap();
        let r = resolve_with_path(&GlobalConfig::default(), Some(d.path().as_os_str()));
        assert_eq!(r.binaries, None);
        assert_eq!(r.errors.len(), 1);
        let r = resolve_with_path(&GlobalConfig::default(), None);
        assert_eq!(r.binaries, None);
    }

    #[test]
    fn configured_never_falls_back() {
        let d = tempfile::tempdir().unwrap();
        exe(d.path(), "maxima");
        let a = exe(d.path(), "maxima-5.47");
        let cfg = GlobalConfig {
            maxima: vec![
                MaximaBinaryConfig { path: a.clone() },
                MaximaBinaryConfig {
                    path: d.path().join("nope"),
                },
                MaximaBinaryConfig {
                    path: "maxima-5.47".into(),
                },
            ],
            ..GlobalConfig::default()
        };
        let r = resolve_with_path(&cfg, Some(d.path().as_os_str()));
        assert_eq!(r.binaries, Some(MaximaBinaries::Configured(vec![a])));
        assert_eq!(r.errors.len(), 1);
        assert_eq!(
            r.warnings.len(),
            1,
            "duplicate warning only, no default warning"
        );

        let cfg = GlobalConfig {
            maxima: vec![MaximaBinaryConfig {
                path: d.path().join("nope"),
            }],
            ..GlobalConfig::default()
        };
        let r = resolve_with_path(&cfg, Some(d.path().as_os_str()));
        assert_eq!(r.binaries, None, "must not pick up 'maxima' from PATH");
    }
}
