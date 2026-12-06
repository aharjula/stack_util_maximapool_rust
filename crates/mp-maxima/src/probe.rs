// SPDX-License-Identifier: GPL-3.0-or-later
//! Asking Maxima binaries what they offer.
//!
//! A Maxima installation can contain several versions, each built for one or
//! more Lisps. `maxima --list-avail` lists the installed (version, Lisp)
//! pairs. Each pair with a supported Lisp (SBCL, CLISP or GCL) is then started
//! once, with `--use-version` and `--lisp`, to run a short batch that prints
//! Maxima's own version and the Lisp's name and version; for CLISP also the
//! path of the runtime (`lisp.run`) that an image must later be started with.
//!
//! Results are cached in `<state_dir>/probe-cache.json`, keyed by the
//! binary's path, modification time and size, so a replaced binary is probed
//! again. Failed probes are not cached. Probes run with `MAXIMA_USERDIR`
//! pointing at an empty directory, so a user's `maxima-init.mac` cannot
//! interfere.

use crate::MaximaVersion;
use crate::process::{Confine, run_with_input, tail};
use mp_config::Lisp;
use mp_sandbox::{Isolation, Profile};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::process::Command;

/// One usable (version, Lisp) installation behind a binary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Probe {
    pub binary: PathBuf,
    pub version: MaximaVersion,
    pub lisp: Lisp,
    /// `lisp-implementation-type`, e.g. "SBCL".
    pub lisp_type: String,
    /// `lisp-implementation-version`, e.g. "2.4.2".
    pub lisp_version: String,
    /// For CLISP: the runtime executable to start `.mem` images with.
    pub clisp_runtime: Option<PathBuf>,
}

/// Everything learnt about one binary.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BinaryProbe {
    pub binary: PathBuf,
    /// mtime and size; a change invalidates the cache entry.
    pub identity: String,
    pub probes: Vec<Probe>,
    /// Installations whose Lisp we cannot build images for: (version, lisp).
    pub unsupported: Vec<(String, String)>,
    pub errors: Vec<String>,
}

pub fn binary_identity(binary: &Path) -> std::io::Result<String> {
    let m = std::fs::metadata(binary)?;
    Ok(format!(
        "mtime={}.{} size={}",
        m.mtime(),
        m.mtime_nsec(),
        m.size()
    ))
}

/// Probes one binary. `scratch_dir` is an empty directory used as
/// `MAXIMA_USERDIR` (so that a user's `maxima-init.mac` cannot interfere)
/// and as the only writable directory of the confined probes.
pub async fn probe_binary(
    binary: &Path,
    scratch_dir: &Path,
    timeout: Duration,
    isolation: &dyn Isolation,
) -> BinaryProbe {
    let confine = Confine {
        isolation,
        profile: Profile::Probe,
        writable: vec![scratch_dir.to_path_buf()],
    };
    let hook = &confine;
    let mut result = BinaryProbe {
        binary: binary.to_path_buf(),
        ..BinaryProbe::default()
    };
    match binary_identity(binary) {
        Ok(id) => result.identity = id,
        Err(e) => {
            result.errors.push(format!("{}: {e}", binary.display()));
            return result;
        }
    }

    let mut cmd = Command::new(binary);
    crate::process::maxima_env(&mut cmd)
        .arg("--list-avail")
        .env("MAXIMA_USERDIR", scratch_dir)
        .current_dir(scratch_dir);
    let installs = match run_with_input(cmd, "", timeout, hook).await {
        Ok(out) if !out.timed_out => parse_list_avail(&out.output),
        Ok(_) => {
            result
                .errors
                .push(format!("{} --list-avail timed out", binary.display()));
            return result;
        }
        Err(e) => {
            result
                .errors
                .push(format!("cannot run {}: {e}", binary.display()));
            return result;
        }
    };
    if installs.is_empty() {
        result.errors.push(format!(
            "{} --list-avail listed no installations",
            binary.display()
        ));
        return result;
    }

    for (version, lisp_name) in installs {
        let Ok(lisp) = lisp_name.parse::<Lisp>() else {
            result.unsupported.push((version, lisp_name));
            continue;
        };
        match probe_install(binary, &version, lisp, scratch_dir, timeout, hook).await {
            Ok(p) => result.probes.push(p),
            Err(e) => result.errors.push(e),
        }
    }
    result
}

/// Parses `version 5.47.0, lisp sbcl` lines.
pub fn parse_list_avail(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|l| {
            let rest = l.trim().strip_prefix("version ")?;
            let (v, lisp) = rest.split_once(", lisp ")?;
            Some((v.trim().to_string(), lisp.trim().to_string()))
        })
        .collect()
}

const PROBE_SCRIPT: &str = r#"linel:100000$ print(sconcat("MPPROBE|", ?\*autoconf\-version\*, "|", ?lisp\-implementation\-type(), "|", ?lisp\-implementation\-version()))$"#;
const CLISP_RUNTIME_SCRIPT: &str =
    r#":lisp (format t "~%MPPROBE-RUNTIME|~a~%" (aref (ext:argv) 0))"#;

async fn probe_install(
    binary: &Path,
    version: &str,
    lisp: Lisp,
    scratch_dir: &Path,
    timeout: Duration,
    hook: &Confine<'_>,
) -> Result<Probe, String> {
    let what = format!("{} (version {version}, lisp {lisp})", binary.display());
    let mut script = PROBE_SCRIPT.to_string();
    if lisp == Lisp::Clisp {
        script.push('\n');
        script.push_str(CLISP_RUNTIME_SCRIPT);
    }
    let mut cmd = Command::new(binary);
    crate::process::maxima_env(&mut cmd)
        .arg(format!("--use-version={version}"))
        .arg(format!("--lisp={}", lisp.maxima_name()))
        .arg("--very-quiet")
        .arg(format!("--batch-string={script}"))
        .env("MAXIMA_USERDIR", scratch_dir)
        .current_dir(scratch_dir);
    let out = run_with_input(cmd, "", timeout, hook)
        .await
        .map_err(|e| format!("cannot run {what}: {e}"))?;
    if out.timed_out {
        return Err(format!("{what}: probe timed out"));
    }
    let line = out
        .output
        .lines()
        .find_map(|l| l.trim().strip_prefix("MPPROBE|"))
        .ok_or_else(|| {
            format!(
                "{what}: probe printed nothing usable:\n{}",
                tail(&out.output, 10)
            )
        })?;
    let fields: Vec<&str> = line.splitn(3, '|').map(str::trim).collect();
    let [reported, lisp_type, lisp_version] = fields[..] else {
        return Err(format!("{what}: malformed probe output '{line}'"));
    };

    let reported: MaximaVersion = reported.parse().map_err(|e| format!("{what}: {e}"))?;
    let listed: MaximaVersion = version.parse().map_err(|e| format!("{what}: {e}"))?;
    if reported != listed {
        return Err(format!("{what}: reports itself as Maxima {reported}"));
    }
    if lisp_from_type(lisp_type) != Some(lisp) {
        return Err(format!("{what}: runs on '{lisp_type}', not {lisp}"));
    }

    let clisp_runtime = if lisp == Lisp::Clisp {
        let rt = out
            .output
            .lines()
            .find_map(|l| l.trim().strip_prefix("MPPROBE-RUNTIME|"))
            .map(|s| PathBuf::from(s.trim()))
            .ok_or_else(|| format!("{what}: could not find the CLISP runtime"))?;
        Some(rt)
    } else {
        None
    };

    Ok(Probe {
        binary: binary.to_path_buf(),
        version: reported,
        lisp,
        lisp_type: lisp_type.to_string(),
        lisp_version: lisp_version.to_string(),
        clisp_runtime,
    })
}

/// Maps `lisp-implementation-type` to a [`Lisp`].
pub fn lisp_from_type(t: &str) -> Option<Lisp> {
    let t = t.to_ascii_uppercase();
    if t.contains("SBCL") {
        Some(Lisp::Sbcl)
    } else if t.contains("CLISP") {
        Some(Lisp::Clisp)
    } else if t.contains("GCL") || t.contains("GNU COMMON LISP") {
        Some(Lisp::Gcl)
    } else {
        None
    }
}

/// Probe results kept between runs in `<state_dir>/probe-cache.json`.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct ProbeCache {
    entries: BTreeMap<PathBuf, BinaryProbe>,
}

impl ProbeCache {
    pub fn load(path: &Path) -> Self {
        std::fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let tmp = path.with_extension("json.tmp");
        std::fs::write(
            &tmp,
            serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?,
        )?;
        std::fs::rename(tmp, path)
    }

    /// The cached result if the binary is unchanged.
    pub fn get(&self, binary: &Path) -> Option<&BinaryProbe> {
        let entry = self.entries.get(binary)?;
        (binary_identity(binary).ok()? == entry.identity).then_some(entry)
    }

    /// Stores a result; failed probes are not cached so they are retried.
    pub fn put(&mut self, probe: BinaryProbe) {
        if probe.errors.is_empty() {
            self.entries.insert(probe.binary.clone(), probe);
        } else {
            self.entries.remove(&probe.binary);
        }
    }
}

/// Probes all binaries, using and updating the cache.
pub async fn probe_all(
    binaries: &[PathBuf],
    cache_path: &Path,
    scratch_dir: &Path,
    timeout: Duration,
    isolation: &dyn Isolation,
) -> Vec<BinaryProbe> {
    let mut cache = ProbeCache::load(cache_path);
    let mut out = Vec::new();
    let mut changed = false;
    for b in binaries {
        if let Some(hit) = cache.get(b) {
            out.push(hit.clone());
            continue;
        }
        let p = probe_binary(b, scratch_dir, timeout, isolation).await;
        cache.put(p.clone());
        changed = true;
        out.push(p);
    }
    if changed {
        if let Err(e) = cache.save(cache_path) {
            tracing::warn!("cannot save probe cache {}: {e}", cache_path.display());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_avail() {
        let text = "Available versions:\nversion 5.49.0, lisp gcl\nversion 5.47.0, lisp sbcl\nversion 5.47.0, lisp ecl\n";
        assert_eq!(
            parse_list_avail(text),
            [
                ("5.49.0".into(), "gcl".into()),
                ("5.47.0".into(), "sbcl".into()),
                ("5.47.0".into(), "ecl".into())
            ]
        );
    }

    #[test]
    fn lisp_types() {
        assert_eq!(lisp_from_type("GNU Common Lisp (GCL)"), Some(Lisp::Gcl));
        assert_eq!(lisp_from_type("SBCL"), Some(Lisp::Sbcl));
        assert_eq!(lisp_from_type("CLISP"), Some(Lisp::Clisp));
        assert_eq!(lisp_from_type("ECL"), None);
    }

    /// Uses a fake `maxima` script so the logic is tested without Maxima.
    #[tokio::test]
    async fn probes_with_fake_binary_and_caches() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let bin = d.path().join("maxima");
        std::fs::write(
            &bin,
            r#"#!/bin/sh
case "$1" in
  --list-avail) printf 'Available versions:\nversion 5.47.0, lisp sbcl\nversion 5.46.0, lisp gcl\nversion 5.47.0, lisp ecl\n';;
  --use-version=5.47.0) echo 'MPPROBE|5.47.0|SBCL|2.4.2';;
  --use-version=5.46.0) echo 'MPPROBE|5.45.0|GNU Common Lisp (GCL)|GCL 2.6.14';;
esac
"#,
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let p = probe_binary(
            &bin,
            d.path(),
            Duration::from_secs(10),
            &mp_sandbox::NoIsolation,
        )
        .await;
        assert_eq!(p.probes.len(), 1);
        assert_eq!(p.probes[0].lisp, Lisp::Sbcl);
        assert_eq!(p.probes[0].lisp_version, "2.4.2");
        assert_eq!(p.unsupported, [("5.47.0".into(), "ecl".into())]);
        assert_eq!(
            p.errors.len(),
            1,
            "version mismatch reported: {:?}",
            p.errors
        );

        // Failed probes are not cached.
        let cache_path = d.path().join("cache.json");
        let mut c = ProbeCache::default();
        c.put(p.clone());
        assert!(c.get(&bin).is_none());
        let mut ok = p;
        ok.errors.clear();
        c.put(ok);
        c.save(&cache_path).unwrap();
        assert!(ProbeCache::load(&cache_path).get(&bin).is_some());
        // Changing the binary invalidates the entry.
        std::fs::write(&bin, "#!/bin/sh\n# changed size\n").unwrap();
        assert!(ProbeCache::load(&cache_path).get(&bin).is_none());
    }
}
