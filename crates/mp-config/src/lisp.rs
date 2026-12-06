// SPDX-License-Identifier: GPL-3.0-or-later
//! Supported Lisp implementations.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// A Lisp that Maxima can be built on and that we know how to save images for.
///
/// Ordering follows preference: `Sbcl < Clisp < Gcl`, so the minimum of a set
/// is the most preferred one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Lisp {
    Sbcl,
    Clisp,
    Gcl,
}

impl Lisp {
    /// All supported Lisps, most preferred first.
    pub const PREFERENCE: [Lisp; 3] = [Lisp::Sbcl, Lisp::Clisp, Lisp::Gcl];

    /// The name Maxima uses for `--lisp=<name>`.
    pub fn maxima_name(self) -> &'static str {
        match self {
            Lisp::Sbcl => "sbcl",
            Lisp::Clisp => "clisp",
            Lisp::Gcl => "gcl",
        }
    }
}

impl fmt::Display for Lisp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.maxima_name())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unsupported Lisp '{0}' (supported: sbcl, clisp, gcl)")]
pub struct UnsupportedLisp(pub String);

impl FromStr for Lisp {
    type Err = UnsupportedLisp;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "sbcl" => Ok(Lisp::Sbcl),
            "clisp" => Ok(Lisp::Clisp),
            "gcl" => Ok(Lisp::Gcl),
            _ => Err(UnsupportedLisp(s.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preference_order() {
        assert!(Lisp::Sbcl < Lisp::Clisp && Lisp::Clisp < Lisp::Gcl);
        assert_eq!([Lisp::Gcl, Lisp::Sbcl].iter().min(), Some(&Lisp::Sbcl));
    }

    #[test]
    fn parse() {
        assert_eq!("SBCL".parse::<Lisp>(), Ok(Lisp::Sbcl));
        assert!("ecl".parse::<Lisp>().is_err());
    }
}
