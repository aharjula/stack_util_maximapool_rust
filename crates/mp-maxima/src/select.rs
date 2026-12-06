// SPDX-License-Identifier: GPL-3.0-or-later
//! Choosing the Maxima installation for an endpoint.
//!
//! The highest version that is both installed and supported by the
//! endpoint's STACK wins. Among installations of the same version the Lisp
//! decides: SBCL before CLISP before GCL (only SBCL images can use the fork
//! spawner). After that, the order in which
//! the binaries are configured decides. `endpoint.toml` can pin the version,
//! the Lisp, or both. When nothing fits, the error lists what is installed
//! and what the endpoint's STACK supports.

use crate::MaximaVersion;
use crate::probe::{BinaryProbe, Probe};
use mp_config::EndpointConfig;
use std::cmp::Reverse;

pub fn select_installation<'a>(
    binaries: &'a [BinaryProbe],
    supported: &[MaximaVersion],
    cfg: &EndpointConfig,
) -> Result<&'a Probe, String> {
    let pinned_version: Option<MaximaVersion> = match &cfg.maxima_version {
        Some(v) => Some(v.parse().map_err(|e| format!("endpoint.toml: {e}"))?),
        None => None,
    };
    if let Some(pv) = pinned_version.as_ref().filter(|pv| !supported.contains(pv)) {
        return Err(format!(
            "endpoint.toml pins Maxima {pv}, which this STACK version does not support ({})",
            range(supported)
        ));
    }

    let all: Vec<(usize, &Probe)> = binaries
        .iter()
        .flat_map(|b| &b.probes)
        .enumerate()
        .collect();
    let best = all
        .iter()
        .filter(|(_, p)| supported.contains(&p.version))
        .filter(|(_, p)| pinned_version.as_ref().is_none_or(|v| &p.version == v))
        .filter(|(_, p)| cfg.lisp.is_none_or(|l| p.lisp == l))
        .max_by_key(|(i, p)| (p.version.clone(), Reverse(p.lisp), Reverse(*i)));

    if let Some((_, p)) = best {
        return Ok(p);
    }

    let mut available: Vec<String> = all
        .iter()
        .map(|(_, p)| format!("{} on {} ({})", p.version, p.lisp, p.binary.display()))
        .collect();
    for b in binaries {
        for (v, l) in &b.unsupported {
            available.push(format!(
                "{v} on {l} (unsupported Lisp, {})",
                b.binary.display()
            ));
        }
    }
    let mut wanted = format!(
        "a Maxima version supported by this STACK ({})",
        range(supported)
    );
    if let Some(v) = &pinned_version {
        wanted = format!("Maxima {v}");
    }
    if let Some(l) = cfg.lisp {
        wanted.push_str(&format!(" on {l}"));
    }
    Err(if available.is_empty() {
        format!("no usable Maxima installation was found; needed {wanted}")
    } else {
        format!(
            "no installation provides {wanted}; available: {}",
            available.join(", ")
        )
    })
}

fn range(supported: &[MaximaVersion]) -> String {
    match (supported.first(), supported.last()) {
        (Some(a), Some(b)) if a != b => format!("{a} to {b}"),
        (Some(a), _) => a.to_string(),
        _ => "none".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mp_config::Lisp;
    use std::path::PathBuf;

    fn probe(bin: &str, v: &str, lisp: Lisp) -> Probe {
        Probe {
            binary: PathBuf::from(bin),
            version: v.parse().unwrap(),
            lisp,
            lisp_type: String::new(),
            lisp_version: String::new(),
            clisp_runtime: None,
        }
    }

    fn bins() -> Vec<BinaryProbe> {
        vec![
            BinaryProbe {
                binary: "/a".into(),
                probes: vec![
                    probe("/a", "5.47.0", Lisp::Gcl),
                    probe("/a", "5.47.0", Lisp::Clisp),
                ],
                unsupported: vec![("5.49.0".into(), "ecl".into())],
                ..Default::default()
            },
            BinaryProbe {
                binary: "/b".into(),
                probes: vec![
                    probe("/b", "5.47.0", Lisp::Sbcl),
                    probe("/b", "5.46.0", Lisp::Sbcl),
                    probe("/b", "5.50.0", Lisp::Sbcl),
                ],
                ..Default::default()
            },
        ]
    }

    fn supported() -> Vec<MaximaVersion> {
        ["5.45.0", "5.46.0", "5.47.0", "5.48.0"]
            .iter()
            .map(|v| v.parse().unwrap())
            .collect()
    }

    #[test]
    fn highest_supported_then_lisp_preference() {
        let b = bins();
        let p = select_installation(&b, &supported(), &EndpointConfig::default()).unwrap();
        assert_eq!((p.version.as_str(), p.lisp), ("5.47.0", Lisp::Sbcl));
    }

    #[test]
    fn pins() {
        let b = bins();
        let cfg = EndpointConfig {
            lisp: Some(Lisp::Gcl),
            ..Default::default()
        };
        let p = select_installation(&b, &supported(), &cfg).unwrap();
        assert_eq!((p.version.as_str(), p.lisp), ("5.47.0", Lisp::Gcl));

        let cfg = EndpointConfig {
            maxima_version: Some("5.46.0".into()),
            ..Default::default()
        };
        let p = select_installation(&b, &supported(), &cfg).unwrap();
        assert_eq!(p.version.as_str(), "5.46.0");

        let cfg = EndpointConfig {
            maxima_version: Some("5.50.0".into()),
            ..Default::default()
        };
        let e = select_installation(&b, &supported(), &cfg).unwrap_err();
        assert!(e.contains("does not support"), "{e}");
    }

    #[test]
    fn error_lists_what_exists() {
        let b = bins();
        let old: Vec<MaximaVersion> = vec!["5.40.0".parse().unwrap()];
        let e = select_installation(&b, &old, &EndpointConfig::default()).unwrap_err();
        assert!(
            e.contains("5.40.0") && e.contains("5.50.0 on sbcl") && e.contains("ecl"),
            "{e}"
        );

        let e = select_installation(&[], &old, &EndpointConfig::default()).unwrap_err();
        assert!(e.starts_with("no usable Maxima installation"), "{e}");
    }
}
