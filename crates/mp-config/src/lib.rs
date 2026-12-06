// SPDX-License-Identifier: GPL-3.0-or-later
//! Configuration for MaximaPool: the global file, the endpoint directories,
//! and fingerprints of what an endpoint is built from.
//!
//! The server is configured entirely through files; nothing is changed over
//! HTTP, and changes take effect at a reload or restart.
//!
//! ```text
//! /etc/maximapool/maximapool.toml     the global configuration
//! <endpoints_dir>/<name>/             one directory per endpoint, served at /<name>/
//!     stack/                          the STACK source tree (qtype_stack) of that version
//!         settings.php                lists the Maxima versions STACK supports
//!         stack/maxima/               STACK's Maxima library, stackmaxima.mac and the rest
//!         stack/cas/                  the PHP that maximalocal.mac is generated from
//!     maximalocal.mac                 optional: STACK's own, from its healthcheck page
//!     endpoint.toml                   optional per-endpoint settings
//! /var/lib/maximapool/                state: probe cache, images, calibration, debug dumps
//! /run/maximapool/                    worker directories and the admin socket
//! ```
//!
//! * [`global`]: `maximapool.toml`: the listen address and TLS, the paths,
//!   the Maxima binaries and gnuplot, limits, the pool, the isolation layers,
//!   logging and debug dumps. Every field has a default.
//! * [`endpoint`]: the optional per-endpoint `endpoint.toml`: pinning a
//!   Maxima version or Lisp, the libraries to load, gnuplot, the pool floor,
//!   the timeout cap, HTTP Basic authentication and the spawner.
//! * [`discovery`]: scanning the endpoints directory into endpoints and their
//!   sources, reporting broken ones rather than skipping them.
//! * [`binaries`]: which Maxima binaries to use, including the fallback to
//!   `maxima` from `PATH` when none are configured.
//! * [`fingerprint`]: content hashes of an endpoint's sources, the basis for
//!   deciding whether its image must be rebuilt.
//! * [`lisp`], [`name`], [`bytesize`]: supported Lisps, valid endpoint names,
//!   and sizes such as `1GiB` in the configuration.
//!
//! Nothing here starts a process; asking the Maxima binaries what they offer
//! is the job of the `mp-maxima` crate.

pub mod binaries;
pub mod bytesize;
pub mod discovery;
pub mod endpoint;
pub mod fingerprint;
pub mod global;
pub mod lisp;
pub mod name;

pub use binaries::{MaximaBinaries, resolve_maxima_binaries};
pub use bytesize::ByteSize;
pub use discovery::{DiscoveredEndpoint, Discovery, EndpointSource, discover_endpoints};
pub use endpoint::EndpointConfig;
pub use fingerprint::{Fingerprint, fingerprint_endpoint_sources};
pub use global::GlobalConfig;
pub use lisp::Lisp;

/// Default location of the global configuration file.
pub const DEFAULT_CONFIG_PATH: &str = "/etc/maximapool/maximapool.toml";

/// Errors that prevent a configuration file from being used at all.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read {path}: {source}")]
    Io {
        path: std::path::PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("cannot parse {path}: {source}")]
    Parse {
        path: std::path::PathBuf,
        #[source]
        source: toml::de::Error,
    },
    #[error("invalid configuration in {path}: {message}")]
    Invalid {
        path: std::path::PathBuf,
        message: String,
    },
}
