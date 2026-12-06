// SPDX-License-Identifier: GPL-3.0-or-later
//! Configuration for MaximaPool.
//!
//! * [`global`]: the global `maximapool.toml`.
//! * [`endpoint`]: the optional per-endpoint `endpoint.toml`.
//! * [`discovery`]: scanning the endpoints directory into endpoint sources.
//! * [`binaries`]: resolving which Maxima binaries to use, including the
//!   `PATH` fallback when none are configured.
//! * [`fingerprint`]: content hashing of endpoint sources, used to decide
//!   when an image must be rebuilt.
//!
//! Nothing here starts processes. Probing binaries is the job of `mp-maxima`.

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
