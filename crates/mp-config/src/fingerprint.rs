// SPDX-License-Identifier: GPL-3.0-or-later
//! Content fingerprints, used to decide whether an image must be rebuilt.
//!
//! The source part covers the whole `stack/stack/maxima` tree,
//! `maximalocal.mac` and `settings.php`, by content only (file names and
//! bytes, never modification times), so touching a file or copying the tree
//! does not cause a rebuild while any real change does. Image building adds
//! further components through [`FingerprintBuilder::component`]: the selected
//! binary's identity, the Maxima version, the Lisp and its version, the
//! rewritten `maximalocal.mac`, the libraries and the versions of the rewrite
//! logic and the image manifest format. The result names the image on disk,
//! which lets a reload tell an unchanged endpoint from a changed one without
//! building, and find an earlier image again when a change is undone.

use crate::discovery::EndpointSource;
use sha2::{Digest, Sha256};
use std::fmt;
use std::io::Read;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Fingerprint(pub [u8; 32]);

impl Fingerprint {
    pub fn to_hex(&self) -> String {
        hex::encode(self.0)
    }
}

impl fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

/// Builds a fingerprint from labelled, length-prefixed parts, so that
/// different splits of the same bytes never collide.
pub struct FingerprintBuilder {
    hasher: Sha256,
}

impl Default for FingerprintBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl FingerprintBuilder {
    pub fn new() -> Self {
        let mut hasher = Sha256::new();
        hasher.update(b"maximapool-fingerprint-v1\0");
        FingerprintBuilder { hasher }
    }

    fn label(&mut self, kind: &[u8], label: &[u8]) {
        self.hasher.update(kind);
        self.hasher.update((label.len() as u64).to_le_bytes());
        self.hasher.update(label);
    }

    /// Adds a named value, e.g. `("lisp", "sbcl")`.
    pub fn component(&mut self, name: &str, value: &[u8]) -> &mut Self {
        self.label(b"C", name.as_bytes());
        self.hasher.update((value.len() as u64).to_le_bytes());
        self.hasher.update(value);
        self
    }

    /// Adds a file's content under a label (normally its relative path).
    pub fn file(&mut self, label: &str, path: &Path) -> std::io::Result<&mut Self> {
        let mut f = std::fs::File::open(path)?;
        let len = f.metadata()?.len();
        self.label(b"F", label.as_bytes());
        self.hasher.update(len.to_le_bytes());
        let mut buf = vec![0u8; 64 * 1024];
        let mut seen = 0u64;
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            seen += n as u64;
            self.hasher.update(&buf[..n]);
        }
        if seen != len {
            return Err(std::io::Error::other(format!(
                "{} changed while being read",
                path.display()
            )));
        }
        Ok(self)
    }

    /// Adds every file below `root`, in sorted order, labelled by
    /// `prefix/relative/path`. Symlinks are recorded by their target and not
    /// followed, so a link cycle cannot hang the scan.
    pub fn tree(&mut self, prefix: &str, root: &Path) -> std::io::Result<&mut Self> {
        let mut entries: Vec<(String, std::path::PathBuf)> = Vec::new();
        collect(root, prefix, &mut entries)?;
        entries.sort();
        for (label, path) in entries {
            let meta = std::fs::symlink_metadata(&path)?;
            if meta.file_type().is_symlink() {
                let target = std::fs::read_link(&path)?;
                self.label(b"L", label.as_bytes());
                let t = target.to_string_lossy();
                self.hasher.update((t.len() as u64).to_le_bytes());
                self.hasher.update(t.as_bytes());
            } else {
                self.file(&label, &path)?;
            }
        }
        Ok(self)
    }

    pub fn finish(&self) -> Fingerprint {
        Fingerprint(self.hasher.clone().finalize().into())
    }
}

fn collect(
    dir: &Path,
    prefix: &str,
    out: &mut Vec<(String, std::path::PathBuf)>,
) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let label = format!("{prefix}/{name}");
        let ft = entry.file_type()?;
        if ft.is_dir() {
            collect(&entry.path(), &label, out)?;
        } else if ft.is_file() || ft.is_symlink() {
            out.push((label, entry.path()));
        }
        // Sockets, fifos and devices have no content worth hashing.
    }
    Ok(())
}

/// A builder primed with all user-supplied sources of an endpoint.
pub fn fingerprint_endpoint_sources(src: &EndpointSource) -> std::io::Result<FingerprintBuilder> {
    let mut b = FingerprintBuilder::new();
    match &src.maximalocal {
        crate::discovery::Maximalocal::File(p) => {
            b.file("maximalocal.mac", p)?;
        }
        crate::discovery::Maximalocal::Generated {
            installhelper,
            units,
        } => {
            b.file("stack/stack/cas/installhelper.class.php", installhelper)?;
            b.file("stack/stack/cas/casstring.units.class.php", units)?;
        }
    }
    b.file("stack/settings.php", &src.settings_php)?;
    b.tree("stack/stack/maxima", &src.stack_maxima_dir)?;
    Ok(b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tree_fp(root: &Path) -> Fingerprint {
        FingerprintBuilder::new().tree("t", root).unwrap().finish()
    }

    #[test]
    fn content_not_mtime() {
        let d = tempfile::tempdir().unwrap();
        fs::create_dir(d.path().join("sub")).unwrap();
        fs::write(d.path().join("a.mac"), "a").unwrap();
        fs::write(d.path().join("sub/b.lisp"), "b").unwrap();
        let fp1 = tree_fp(d.path());

        // Rewriting the same content keeps the fingerprint.
        fs::write(d.path().join("a.mac"), "a").unwrap();
        assert_eq!(fp1, tree_fp(d.path()));

        fs::write(d.path().join("sub/b.lisp"), "B").unwrap();
        let fp2 = tree_fp(d.path());
        assert_ne!(fp1, fp2);

        fs::write(d.path().join("sub/c.mac"), "").unwrap();
        assert_ne!(fp2, tree_fp(d.path()));
    }

    #[test]
    fn rename_changes_fingerprint() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("a"), "x").unwrap();
        let fp1 = tree_fp(d.path());
        fs::rename(d.path().join("a"), d.path().join("b")).unwrap();
        assert_ne!(fp1, tree_fp(d.path()));
    }

    #[test]
    fn components_are_unambiguous() {
        let a = FingerprintBuilder::new().component("ab", b"c").finish();
        let b = FingerprintBuilder::new().component("a", b"bc").finish();
        assert_ne!(a, b);
    }

    #[test]
    fn symlink_cycles_do_not_hang() {
        let d = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(d.path(), d.path().join("loop")).unwrap();
        let _ = tree_fp(d.path());
    }
}
