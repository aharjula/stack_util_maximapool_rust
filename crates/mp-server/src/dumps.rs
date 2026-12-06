// SPDX-License-Identifier: GPL-3.0-or-later
//! Opt-in dumps of failed and timed-out requests, for debugging STACK
//! questions (`[debug]`).
//!
//! Inputs contain student answers, which are personal data, so they are never
//! logged. When `dump_failed_requests` is enabled, a request that timed out,
//! hit the memory limit or failed is written to
//! `<state_dir>/debug-dumps/` as one private (mode 0600) JSON file holding the
//! endpoint, the outcome, the timeout, the `URL_BASE`, the input and the
//! output. At most `dump_max_count` files are kept, none older than
//! `dump_max_age`.

use serde::Serialize;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub struct Dumper {
    dir: PathBuf,
    max_count: usize,
    max_age: Duration,
}

#[derive(Serialize)]
pub struct Dump<'a> {
    pub endpoint: &'a str,
    pub outcome: &'a str,
    pub timeout_ms: u128,
    pub url_base: Option<&'a str>,
    pub input: &'a str,
    pub output: &'a str,
}

impl Dumper {
    pub fn from_config(cfg: &mp_config::GlobalConfig) -> Option<Dumper> {
        cfg.debug.dump_failed_requests.then(|| Dumper {
            dir: cfg.state_dir.join("debug-dumps"),
            max_count: cfg.debug.dump_max_count as usize,
            max_age: cfg.debug.dump_max_age,
        })
    }

    /// Writes a dump and prunes old ones, off the async threads.
    pub fn dump(&self, d: &Dump<'_>) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let name = format!("{}-{}-{}.json", now.as_millis(), d.endpoint, d.outcome);
        let body = serde_json::to_vec_pretty(d).expect("dump serialises");
        let (dir, max_count, max_age) = (self.dir.clone(), self.max_count, self.max_age);
        let write = move || {
            if let Err(e) = write_and_prune(&dir, &name, &body, max_count, max_age) {
                tracing::warn!("cannot write a debug dump to {}: {e}", dir.display());
            }
        };
        if tokio::runtime::Handle::try_current().is_ok() {
            tokio::task::spawn_blocking(write);
        } else {
            write();
        }
    }
}

fn write_and_prune(
    dir: &PathBuf,
    name: &str,
    body: &[u8],
    max_count: usize,
    max_age: Duration,
) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    use std::io::Write;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dir.join(name))?
        .write_all(body)?;
    let mut files: Vec<(SystemTime, PathBuf)> = std::fs::read_dir(dir)?
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    files.sort();
    let now = SystemTime::now();
    let excess = files.len().saturating_sub(max_count);
    for (i, (t, p)) in files.iter().enumerate() {
        let old = now.duration_since(*t).unwrap_or_default() > max_age;
        if i < excess || old {
            let _ = std::fs::remove_file(p);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_at_most_max_count() {
        let dir = tempfile::tempdir().unwrap();
        let d = Dumper {
            dir: dir.path().join("dumps"),
            max_count: 3,
            max_age: Duration::from_secs(3600),
        };
        for i in 0..5 {
            let ep = format!("e{i}");
            d.dump(&Dump {
                endpoint: &ep,
                outcome: "timeout",
                timeout_ms: 1,
                url_base: None,
                input: "1+1;",
                output: "",
            });
        }
        let n = std::fs::read_dir(dir.path().join("dumps")).unwrap().count();
        assert_eq!(n, 3);
    }
}
