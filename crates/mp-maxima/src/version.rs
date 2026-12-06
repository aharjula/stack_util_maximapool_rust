// SPDX-License-Identifier: GPL-3.0-or-later
//! Maxima version numbers such as `5.47.0`: two to four numeric parts,
//! compared part by part as numbers, so that `5.10.0` sorts after `5.9.1`,
//! and missing parts count as zero, so that `5.47` equals `5.47.0`.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::cmp::Ordering;
use std::fmt;
use std::str::FromStr;

/// A dotted numeric version. Ordering is numeric per component, with missing
/// trailing components treated as zero (`5.47` == `5.47.0`).
#[derive(Debug, Clone, Eq)]
pub struct MaximaVersion {
    parts: Vec<u32>,
    text: String,
}

impl MaximaVersion {
    pub fn parts(&self) -> &[u32] {
        &self.parts
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// STACK's `MAXIMA_VERSION_NUM_EXPECTED`: the version without its leading
    /// "5." as a float, e.g. `47.0` for 5.47.0 and `42.1` for 5.42.1.
    pub fn stack_version_num(&self) -> String {
        let minor = self.parts.get(1).copied().unwrap_or(0);
        let patch = self.parts.get(2).copied().unwrap_or(0);
        format!("{minor}.{patch}")
    }

    fn key(&self, i: usize) -> u32 {
        self.parts.get(i).copied().unwrap_or(0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("'{0}' is not a Maxima version number")]
pub struct InvalidVersion(String);

impl FromStr for MaximaVersion {
    type Err = InvalidVersion;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let t = s.trim();
        let parts: Result<Vec<u32>, _> = t.split('.').map(str::parse).collect();
        match parts {
            Ok(parts) if (2..=4).contains(&parts.len()) => Ok(MaximaVersion {
                parts,
                text: t.to_string(),
            }),
            _ => Err(InvalidVersion(s.to_string())),
        }
    }
}

impl PartialEq for MaximaVersion {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Ord for MaximaVersion {
    fn cmp(&self, other: &Self) -> Ordering {
        let n = self.parts.len().max(other.parts.len());
        (0..n)
            .map(|i| self.key(i).cmp(&other.key(i)))
            .find(|o| o.is_ne())
            .unwrap_or(Ordering::Equal)
    }
}

impl PartialOrd for MaximaVersion {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl std::hash::Hash for MaximaVersion {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        let mut p = self.parts.clone();
        while p.last() == Some(&0) {
            p.pop();
        }
        p.hash(state);
    }
}

impl fmt::Display for MaximaVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl Serialize for MaximaVersion {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.text)
    }
}

impl<'de> Deserialize<'de> for MaximaVersion {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        String::deserialize(d)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> MaximaVersion {
        s.parse().unwrap()
    }

    #[test]
    fn ordering() {
        assert!(v("5.42.10") > v("5.42.2"));
        assert!(v("5.49.0") > v("5.48.1"));
        assert_eq!(v("5.47"), v("5.47.0"));
        assert!("default".parse::<MaximaVersion>().is_err());
        assert!("5".parse::<MaximaVersion>().is_err());
    }

    #[test]
    fn stack_num() {
        assert_eq!(v("5.47.0").stack_version_num(), "47.0");
        assert_eq!(v("5.42.1").stack_version_num(), "42.1");
    }
}
