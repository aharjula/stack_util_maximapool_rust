// SPDX-License-Identifier: GPL-3.0-or-later
//! The state shared by the HTTP handlers.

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
    pub max_request_timeout: Duration,
    /// The endpoint's own floor (`endpoint.toml`); `None` uses the default.
    pub floor: Option<u32>,
    /// The spawner the configuration asks for.
    pub spawner: mp_config::global::SpawnerKind,
    pub image: Option<ImageInfo>,
    pub building_since_unix: Option<u64>,
    pub error: Option<String>,
    pub warnings: Vec<String>,
}

/// The image an endpoint serves from, for the status pages.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ImageInfo {
    pub maxima_version: String,
    pub lisp: String,
    pub lisp_version: String,
    pub stack_library_version: String,
    pub libraries: Vec<String>,
    pub built_at_unix: u64,
    pub build_seconds: f64,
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
    pub version: &'static str,
    pub started_unix: u64,
    pub isolation: Vec<(&'static str, bool)>,
    pub capabilities: Vec<&'static str>,
    pub warnings: Vec<String>,
}

impl ServerInfo {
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
    pub default_timeout: Duration,
    /// Suggested `Retry-After` for 503 responses.
    pub retry_after: Duration,
    /// Maximum request body.
    pub max_body: usize,
}

impl RequestSettings {
    pub fn from_config(cfg: &mp_config::GlobalConfig) -> Self {
        RequestSettings {
            default_timeout: cfg.limits.default_request_timeout,
            retry_after: Duration::from_secs(10),
            max_body: 16 << 20,
        }
    }
}

pub struct App<S: Spawner> {
    pub pool: Pool<S>,
    pub endpoints: RwLock<HashMap<String, EndpointInfo>>,
    requests: RwLock<RequestSettings>,
    pub metrics: Metrics,
    pub server: ServerInfo,
    pub auth: AuthCache,
    dumper: RwLock<Option<Arc<Dumper>>>,
}

impl<S: Spawner> App<S> {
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

    pub fn request_settings(&self) -> RequestSettings {
        self.requests.read().expect("settings lock").clone()
    }

    /// Applies reloaded settings (`max_body` stays: the router has it).
    pub fn set_request_settings(&self, new: RequestSettings) {
        let mut r = self.requests.write().expect("settings lock");
        let max_body = r.max_body;
        *r = RequestSettings { max_body, ..new };
    }

    pub fn dumper(&self) -> Option<Arc<Dumper>> {
        self.dumper.read().expect("dumper lock").clone()
    }

    pub fn set_dumper(&self, d: Option<Dumper>) {
        *self.dumper.write().expect("dumper lock") = d.map(Arc::new);
    }

    pub fn endpoint(&self, name: &str) -> Option<EndpointInfo> {
        self.endpoints
            .read()
            .expect("endpoints lock")
            .get(name)
            .cloned()
    }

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

    pub fn remove_endpoint(&self, name: &str) {
        self.endpoints.write().expect("endpoints lock").remove(name);
        self.pool.remove(name);
    }
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
