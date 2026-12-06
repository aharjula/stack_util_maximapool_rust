// SPDX-License-Identifier: GPL-3.0-or-later
//! The state shared by the HTTP handlers, the admin socket and the reload
//! logic.
//!
//! [`App`] holds the [`Pool`] and, for each endpoint, an [`EndpointInfo`]: the
//! part of its configuration the request path needs (authentication, the
//! timeout cap, the pool floor), its current [`ImageInfo`] once an image
//! serves, or the error that keeps it from serving. Request handlers only read
//! this table; [`crate::reload`] changes it, always together with the pool, so
//! that the table and the pool agree on whether an endpoint is building,
//! ready or failed:
//!
//! * [`App::endpoint_building`]: requests queue until the image is ready.
//! * [`App::endpoint_ready`]: workers start from the new image; any worker
//!   from an older image is discarded.
//! * [`App::endpoint_failed`]: requests get `500` until a reload fixes it.
//! * [`App::remove_endpoint`]: the name answers `404` again.
//!
//! Settings that a reload may change at run time (request timeouts, the debug
//! dumper) sit behind locks here and are read per request.

use crate::auth::AuthCache;
use crate::dumps::Dumper;
use crate::metrics::Metrics;
use mp_pool::{Pool, Spawner};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// What the HTTP layer needs to know about an endpoint, besides the pool.
#[derive(Debug, Clone, Default)]
pub struct EndpointInfo {
    /// Username to password hash; `None` means no authentication.
    pub auth: Option<BTreeMap<String, String>>,
    /// The longest timeout a request may ask for.
    pub max_request_timeout: Duration,
    /// The endpoint's own floor (`endpoint.toml`); `None` uses the default.
    pub floor: Option<u32>,
    /// The spawner the configuration asks for.
    pub spawner: mp_config::global::SpawnerKind,
    /// The image that serves, once one does.
    pub image: Option<ImageInfo>,
    /// When its current build started (Unix seconds), while it builds.
    pub building_since_unix: Option<u64>,
    /// Why it cannot serve, if it cannot.
    pub error: Option<String>,
    /// Warnings from its last build or reload, for the status page.
    pub warnings: Vec<String>,
}

/// The image an endpoint serves from, for the status pages.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ImageInfo {
    /// The Maxima version the image runs.
    pub maxima_version: String,
    /// The Lisp it runs on.
    pub lisp: String,
    /// That Lisp's own version.
    pub lisp_version: String,
    /// `stackmaximaversion` of the STACK library loaded into it.
    pub stack_library_version: String,
    /// The Maxima libraries loaded into it.
    pub libraries: Vec<String>,
    /// When it was built (Unix seconds).
    pub built_at_unix: u64,
    /// How long the build took.
    pub build_seconds: f64,
    /// The image's fingerprint.
    pub fingerprint: String,
    /// The spawner in use: "fork" or "exec" (also when "fork" was asked for
    /// but the image does not run on SBCL).
    pub spawner: String,
}

impl From<&mp_maxima::image::Manifest> for ImageInfo {
    fn from(m: &mp_maxima::image::Manifest) -> Self {
        ImageInfo {
            maxima_version: m.maxima_version.to_string(),
            lisp: m.lisp.to_string(),
            lisp_version: m.lisp_version.clone(),
            stack_library_version: m.stack_library_version.clone(),
            libraries: m.libraries.clone(),
            built_at_unix: m.built_at_unix,
            build_seconds: m.build_seconds,
            fingerprint: m.fingerprint.clone(),
            spawner: "exec".into(),
        }
    }
}

/// Facts about the server process, for the status pages.
#[derive(Debug, Clone, Serialize, Default)]
pub struct ServerInfo {
    /// The server's version.
    pub version: &'static str,
    /// When the server started (Unix seconds).
    pub started_unix: u64,
    /// Each isolation layer and whether it is active.
    pub isolation: Vec<(&'static str, bool)>,
    /// The capabilities the server kept.
    pub capabilities: Vec<&'static str>,
    /// Warnings from setting up the sandbox.
    pub warnings: Vec<String>,
}

impl ServerInfo {
    /// The facts shown on every status page.
    pub fn new(
        isolation: Vec<(&'static str, bool)>,
        capabilities: Vec<&'static str>,
        warnings: Vec<String>,
    ) -> Self {
        ServerInfo {
            version: env!("CARGO_PKG_VERSION"),
            started_unix: now_unix(),
            isolation,
            capabilities,
            warnings,
        }
    }
}

/// Request handling settings from the global configuration.
#[derive(Debug, Clone)]
pub struct RequestSettings {
    /// Timeout for requests that do not give one.
    pub default_timeout: Duration,
    /// Suggested `Retry-After` for 503 responses.
    pub retry_after: Duration,
    /// The largest request body (`limits.max_request_body`).
    pub max_body: usize,
}

impl RequestSettings {
    /// The settings from the global configuration.
    pub fn from_config(cfg: &mp_config::GlobalConfig) -> Self {
        RequestSettings {
            default_timeout: cfg.limits.default_request_timeout,
            retry_after: Duration::from_secs(10),
            max_body: usize::try_from(cfg.limits.max_request_body.0).unwrap_or(usize::MAX),
        }
    }
}

/// Everything the HTTP handlers, the admin socket and reloads share.
pub struct App<S: Spawner> {
    /// The pool of workers, for all endpoints.
    pub pool: Pool<S>,
    /// The endpoints by name, as the request path needs them.
    pub endpoints: RwLock<HashMap<String, EndpointInfo>>,
    requests: RwLock<RequestSettings>,
    /// Request statistics for `/metrics`.
    pub metrics: Metrics,
    /// Facts about the server for the status pages.
    pub server: ServerInfo,
    /// Remembers verified credentials.
    pub auth: AuthCache,
    dumper: RwLock<Option<Arc<Dumper>>>,
}

impl<S: Spawner> App<S> {
    /// The shared state, with no endpoints registered yet.
    pub fn new(
        pool: Pool<S>,
        requests: RequestSettings,
        server: ServerInfo,
        dumper: Option<Dumper>,
    ) -> Self {
        App {
            pool,
            endpoints: RwLock::new(HashMap::new()),
            requests: RwLock::new(requests),
            metrics: Metrics::default(),
            server,
            auth: AuthCache::default(),
            dumper: RwLock::new(dumper.map(Arc::new)),
        }
    }

    /// The current request settings (a reload may change them).
    pub fn request_settings(&self) -> RequestSettings {
        self.requests.read().expect("settings lock").clone()
    }

    /// Applies reloaded settings; requests that start afterwards use them.
    pub fn set_request_settings(&self, new: RequestSettings) {
        *self.requests.write().expect("settings lock") = new;
    }

    /// The debug dumper, if `[debug]` enables dumps.
    pub fn dumper(&self) -> Option<Arc<Dumper>> {
        self.dumper.read().expect("dumper lock").clone()
    }

    /// Replaces the debug dumper (on reload).
    pub fn set_dumper(&self, d: Option<Dumper>) {
        *self.dumper.write().expect("dumper lock") = d.map(Arc::new);
    }

    /// A copy of an endpoint's information, if it exists.
    pub fn endpoint(&self, name: &str) -> Option<EndpointInfo> {
        self.endpoints
            .read()
            .expect("endpoints lock")
            .get(name)
            .cloned()
    }

    /// Changes an endpoint's information, creating it if needed.
    pub fn update_endpoint(&self, name: &str, f: impl FnOnce(&mut EndpointInfo)) {
        let mut eps = self.endpoints.write().expect("endpoints lock");
        f(eps.entry(name.to_string()).or_default());
    }

    /// Registers an endpoint whose image is being built; requests queue.
    pub fn endpoint_building(&self, name: &str, info: EndpointInfo, floor: Option<u32>) {
        self.update_endpoint(name, |e| {
            *e = EndpointInfo {
                building_since_unix: Some(now_unix()),
                image: None,
                error: None,
                ..info
            }
        });
        self.pool.set_building(name, floor);
    }

    /// The endpoint's image is ready.
    pub fn endpoint_ready(
        &self,
        name: &str,
        image: S::Image,
        info: ImageInfo,
        floor: Option<u32>,
        warnings: Vec<String>,
    ) {
        self.update_endpoint(name, |e| {
            e.image = Some(info);
            e.building_since_unix = None;
            e.error = None;
            e.warnings = warnings;
        });
        self.pool.set_ready(name, image, floor);
    }

    /// The endpoint cannot serve: requests get 500 until it is fixed.
    pub fn endpoint_failed(&self, name: &str, error: String, warnings: Vec<String>) {
        self.update_endpoint(name, |e| {
            e.image = None;
            e.building_since_unix = None;
            e.error = Some(error.clone());
            e.warnings = warnings;
        });
        self.pool.set_failed(name, &error);
    }

    /// Removes an endpoint: its name answers `404` from now on.
    pub fn remove_endpoint(&self, name: &str) {
        self.endpoints.write().expect("endpoints lock").remove(name);
        self.pool.remove(name);
    }
}

/// Seconds since the Unix epoch.
pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
