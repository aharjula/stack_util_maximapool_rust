// SPDX-License-Identifier: GPL-3.0-or-later
//! The HTTP interface: STACK's evaluation protocol and the read-only pages.
//!
//! The protocol is the one STACK's `connector.server.class.php` speaks to a
//! Maxima server, and the one goemaxima and the earlier Java MaximaPool
//! implement, so STACK needs no changes: its Maxima server URL points at
//! `http://host:port/<name>/`.
//!
//! # Routes
//!
//! | Request | Answer |
//! |---|---|
//! | `POST /<name>` or `POST /<name>/` | an evaluation, see below |
//! | `GET /` | an overview of all endpoints; endpoints with authentication show only their name and state |
//! | `GET /<name>/` | the endpoint's status page: pool sizes, request rate, startup times, memory, its image and build warnings, the active isolation layers, and the request statistics of `/metrics` (outcomes; queue wait, execution time, request and response sizes as mean, largest and percentiles). JSON with `Accept: application/json` or `?format=json` |
//! | `GET /<name>/?health=1` | a real evaluation through the pool, as in goemaxima |
//! | `GET /metrics` | Prometheus metrics, see [`crate::metrics`] |
//! | `GET /healthz` | `200` while the process runs |
//! | `GET /readyz` | `200` when every endpoint is ready, otherwise (or with no endpoints at all) `503` |
//!
//! No page offers a form for evaluating code. Unknown endpoints get `404`.
//!
//! # An evaluation request, step by step
//!
//! **1. Routing.** The router of [`router`] sends `POST /<name>` and
//! `POST /<name>/` to the evaluation handler. The endpoint is looked up in the endpoint table of
//! [`crate::app::App`]; an unknown name gets `404`. The table changes only on
//! reload, so a request that found its endpoint keeps the information it read
//! even if a reload happens while it runs.
//!
//! **2. Authentication.** If the endpoint's `endpoint.toml` lists users, the
//! `Authorization` header must carry HTTP Basic credentials that match one of
//! their argon2 or bcrypt hashes ([`crate::auth`]). Otherwise the answer is
//! `401` with a `WWW-Authenticate: Basic` challenge. STACK uses curl with
//! `CURLAUTH_ANY`, which first sends every request without credentials and
//! needs that challenge to choose Basic, so with authentication each STACK
//! request costs one extra `401` round trip (counted as `unauthorized`).
//!
//! **3. Reading the form.** Only now is the body read, and at most
//! `limits.max_request_body` (2 MiB by default) of it: a larger body gets
//! `413` without being read further. Real STACK requests stay well below
//! that, so a larger one is more likely an attempt to tie up the server. The
//! limit is read for every request, so a reload changes it at once. The body is parsed as
//! `application/x-www-form-urlencoded` whatever its `Content-Type`; fields in
//! the query string count too, and the first occurrence of a field wins, the
//! body before the query:
//!
//! * `input`, the Maxima code, is required: missing or blank gives `400`.
//! * `timeout` is in milliseconds and may be fractional, because STACK
//!   computes it from seconds. Missing or empty means the default
//!   (`limits.default_request_timeout`, 3 s); a value that is not a
//!   non-negative number gives `400`. It is capped at the endpoint's
//!   `max_request_timeout`, or the global one (default 30 s).
//! * `ploturlbase` is the URL under which STACK will serve the plots. Unless
//!   it is the literal placeholder `!ploturl!`, the code is preceded by
//!   `URL_BASE: "<value>"$`, which is how STACK's plot functions learn it.
//! * `version` is ignored: the endpoint's path decides the STACK version.
//!
//! **4. Waiting for a worker.** The handler asks the pool for one of the
//! endpoint's ready workers ([`mp_pool::Pool::acquire`]). Usually one is
//! waiting and is handed over at once. Otherwise the request joins the
//! endpoint's queue; the pool controller counts queued requests towards the
//! number of workers the endpoint needs and starts more, within the memory
//! budget and the limit on parallel startups. A request waits at most
//! `limits.queue_wait_limit` (default 60 s), and gets `503` with
//! `Retry-After` when that runs out. While the endpoint's image is still
//! being built, at startup or after a reload changed it, requests wait in the
//! same way. If the build failed, the answer is `500` at once, until a reload
//! fixes it. The request's own timeout does not run while it waits.
//!
//! **5. Evaluating.** The worker is a Maxima process that was started from the
//! endpoint's saved image, ran STACK's per-process setup and is now blocked
//! reading its standard input ([`mp_pool::exec`]). It is sent the optional
//! `URL_BASE` assignment, the input, and a command that prints a fresh random
//! marker, and then its input is closed. Everything it prints up to the
//! marker is the output. The evaluation ends when the marker appears or the
//! process exits (for example after `quit()`). If the timeout runs out first,
//! every process of the worker is killed and the output printed so far is
//! kept. A worker that hit its cgroup's memory limit is reported as such. Plot
//! files are whatever the worker left in its `output/` directory, where
//! STACK's plot functions write them.
//!
//! **6. Cleaning up.** Whatever happened, the worker is used only once: its
//! whole process tree is killed, its directory removed, its cgroup deleted and
//! its user id returned to the free pool. This happens on a blocking thread,
//! so the response does not wait for it.
//!
//! **7. Responding.**
//!
//! | Result | Status | Body |
//! |---|---|---|
//! | completed, no plot files | `200`, `text/plain;charset=UTF-8` | the output |
//! | completed, with plot files | `200`, `application/zip` | an entry `OUTPUT` with the output, then each file as `/<path relative to output/>`, stored uncompressed |
//! | timed out | `416` | the partial output |
//! | memory limit hit | `500` | a short reason |
//! | any other failure | `500` | a short reason; details only in the server log |
//!
//! STACK treats `416` as a timeout and shows the partial output to the
//! teacher. `500` bodies are deliberately generic: build errors appear on the
//! endpoint's status page, never in responses.
//!
//! **8. Accounting.** The outcome, the time spent waiting for a worker and the
//! evaluation time go into [`crate::metrics`]. A successful request is logged
//! at debug level, any other at info level, with its status, timeout and
//! duration but never its input or output: those are student answers. With
//! `[debug] dump_failed_requests`, timed-out and failed requests are written
//! to private files for later inspection ([`crate::dumps`]).
//!
//! # The health check
//!
//! `GET /<name>/?health=1` (with or without the trailing slash) runs a real
//! evaluation through the pool: it writes a file in the worker's directory and
//! prints it back, which exercises the file system as well as Maxima. It
//! needs authentication if the endpoint has it, and it is not counted as a
//! request.

use crate::app::{App, EndpointInfo};
use crate::dumps::Dump;
use crate::metrics::{EndpointMetrics, Outcome};
use axum::Router;
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Path, RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use mp_pool::{AcquireError, ExecRequest, ExecResult, ExecStatus, Spawner};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

const TEXT: &str = "text/plain;charset=UTF-8";
const PLOTURL_PLACEHOLDER: &str = "!ploturl!";
const HEALTH_TIMEOUT: Duration = Duration::from_secs(10);
const HEALTH_MARKER: &str = "healthcheck successful";

/// The goemaxima health check: write a file in the worker's directory and
/// print it back, which exercises the filesystem as well as Maxima.
fn health_input() -> String {
    format!(
        "MPHC_F: sconcat({}(), \"healthcheck\")$\n\
         stringout(MPHC_F, sconcat(\"healthcheck \", \"successful\"))$\n\
         printfile(MPHC_F)$\n",
        mp_maxima::rewrite::WORK_DIR_FN
    )
}

/// The HTTP routes, served by `axum` on the listening socket. The
/// evaluation handler enforces the body limit itself, from the current
/// request settings, so that a reload can change it.
pub fn router<S: Spawner>(app: Arc<App<S>>) -> Router {
    Router::new()
        .route("/", get(overview::<S>))
        .route("/healthz", get(|| async { text(StatusCode::OK, "ok\n") }))
        .route("/readyz", get(readyz::<S>))
        .route("/metrics", get(metrics::<S>))
        .route("/{name}", get(endpoint_get::<S>).post(evaluate::<S>))
        .route("/{name}/", get(endpoint_get::<S>).post(evaluate::<S>))
        .layer(DefaultBodyLimit::disable())
        .with_state(app)
}

fn text(status: StatusCode, body: impl Into<String>) -> Response {
    (status, [(header::CONTENT_TYPE, TEXT)], body.into()).into_response()
}

fn not_found() -> Response {
    text(StatusCode::NOT_FOUND, "404 - no such endpoint\n")
}

/// Form fields from an urlencoded body (STACK) and the query string; the
/// first occurrence wins, the body before the query.
fn form(body: &[u8], query: Option<&str>) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let pairs =
        form_urlencoded::parse(body).chain(form_urlencoded::parse(query.unwrap_or("").as_bytes()));
    for (k, v) in pairs {
        map.entry(k.into_owned()).or_insert_with(|| v.into_owned());
    }
    map
}

/// `timeout` in milliseconds: missing or empty gives the default; it is
/// capped at the endpoint's maximum. Fractions are accepted (STACK computes
/// it from seconds).
pub fn parse_timeout(
    field: Option<&str>,
    default: Duration,
    max: Duration,
) -> Result<Duration, String> {
    let t = match field.map(str::trim) {
        None | Some("") => default,
        Some(s) => match s.parse::<f64>() {
            Ok(ms) if ms.is_finite() && ms >= 0.0 => Duration::from_secs_f64(ms / 1000.0),
            _ => return Err(format!("invalid timeout '{s}'")),
        },
    };
    Ok(t.min(max))
}

/// `None` if access is allowed, else the 401 response.
async fn authorize<S: Spawner>(
    app: &App<S>,
    info: &EndpointInfo,
    name: &str,
    headers: &HeaderMap,
) -> Option<Response> {
    let users = info.auth.as_ref()?;
    let header = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    if app.auth.check(users, header).await {
        return None;
    }
    let mut r = text(StatusCode::UNAUTHORIZED, "401 - authentication required\n");
    let challenge = format!("Basic realm=\"maximapool /{name}/\", charset=\"UTF-8\"");
    r.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_str(&challenge).expect("valid header"),
    );
    Some(r)
}

/// `POST /<name>`: steps 1–3 and 8 of the module documentation. Finds the
/// endpoint, checks authentication, reads the form into an
/// [`ExecRequest`], hands it to [`run`], then counts, logs and (if enabled)
/// dumps the outcome. Returns whatever response [`run`] produced.
async fn evaluate<S: Spawner>(
    State(app): State<Arc<App<S>>>,
    Path(name): Path<String>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let Some(info) = app.endpoint(&name) else {
        return not_found();
    };
    let m = app.metrics.endpoint(&name);
    if let Some(r) = authorize(&app, &info, &name, &headers).await {
        m.count(Outcome::Unauthorized);
        return r;
    }
    // Read only after authorisation, and never more than the limit.
    let limit = app.request_settings().max_body;
    let body = match axum::body::to_bytes(body, limit).await {
        Ok(b) => b,
        Err(_) => {
            m.count(Outcome::BadRequest);
            tracing::info!(
                endpoint = %name,
                status = 413,
                limit,
                "request body larger than limits.max_request_body"
            );
            return text(
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("413 - request body larger than {limit} bytes (limits.max_request_body)\n"),
            );
        }
    };
    m.request_size.observe_value(body.len() as u64);
    let f = form(&body, query.as_deref());
    let Some(input) = f.get("input").filter(|i| !i.trim().is_empty()) else {
        m.count(Outcome::BadRequest);
        return text(StatusCode::BAD_REQUEST, "400 - bad request (no input)\n");
    };
    let timeout = match parse_timeout(
        f.get("timeout").map(String::as_str),
        app.request_settings().default_timeout,
        info.max_request_timeout,
    ) {
        Ok(t) => t,
        Err(e) => {
            m.count(Outcome::BadRequest);
            return text(
                StatusCode::BAD_REQUEST,
                format!("400 - bad request ({e})\n"),
            );
        }
    };
    let url_base = f
        .get("ploturlbase")
        .filter(|v| *v != PLOTURL_PLACEHOLDER)
        .cloned();
    let req = ExecRequest {
        input: input.clone(),
        timeout,
        url_base,
    };
    let started = Instant::now();
    let (outcome, response, result) = run(&app, &name, &m, req.clone()).await;
    m.count(outcome);
    if result.is_some() {
        if let Some(n) = axum::body::HttpBody::size_hint(response.body()).exact() {
            m.response_size.observe_value(n);
        }
    }
    let elapsed = started.elapsed();
    match outcome {
        Outcome::Ok => {
            tracing::debug!(endpoint = %name, status = 200, ms = elapsed.as_millis(), "request")
        }
        _ => tracing::info!(
            endpoint = %name,
            status = response.status().as_u16(),
            outcome = outcome.label(),
            timeout_ms = timeout.as_millis(),
            ms = elapsed.as_millis(),
            "request"
        ),
    }
    let dump = matches!(
        outcome,
        Outcome::Timeout | Outcome::MemoryLimit | Outcome::Error
    );
    if let (Some(d), Some(r), true) = (app.dumper(), &result, dump) {
        d.dump(&Dump {
            endpoint: &name,
            outcome: outcome.label(),
            timeout_ms: timeout.as_millis(),
            url_base: req.url_base.as_deref(),
            input: &req.input,
            output: &r.output,
        });
    }
    response
}

/// Steps 4–7 of the module documentation: waits for a worker of the
/// endpoint ([`mp_pool::Pool::acquire`]), lets it evaluate the request
/// ([`mp_pool::pool::WorkerLease::execute`], which also destroys the
/// worker), and turns its [`ExecResult`] into a response. The result is
/// returned as well, for the debug dumps; it is `None` when no worker was
/// obtained.
async fn run<S: Spawner>(
    app: &App<S>,
    name: &str,
    m: &EndpointMetrics,
    req: ExecRequest,
) -> (Outcome, Response, Option<ExecResult>) {
    let waited = Instant::now();
    let lease = match app.pool.acquire(name).await {
        Ok(l) => l,
        Err(e) => {
            let (o, r) = acquire_error(app, e);
            return (o, r, None);
        }
    };
    m.queue_wait.observe(waited.elapsed());
    let t0 = Instant::now();
    let result = lease.execute(req).await;
    m.execution.observe(t0.elapsed());
    let (outcome, response) = match &result.status {
        ExecStatus::Completed if result.files.is_empty() => {
            (Outcome::Ok, text(StatusCode::OK, result.output.clone()))
        }
        ExecStatus::Completed => match zip_output(&result.output, &result.files) {
            Ok(bytes) => (
                Outcome::Ok,
                (
                    StatusCode::OK,
                    [(header::CONTENT_TYPE, "application/zip")],
                    Body::from(bytes),
                )
                    .into_response(),
            ),
            Err(e) => {
                tracing::error!("cannot build the zip response: {e}");
                (
                    Outcome::Error,
                    text(StatusCode::INTERNAL_SERVER_ERROR, "500 - internal error\n"),
                )
            }
        },
        ExecStatus::TimedOut => (
            Outcome::Timeout,
            text(StatusCode::RANGE_NOT_SATISFIABLE, result.output.clone()),
        ),
        ExecStatus::MemoryLimit => (
            Outcome::MemoryLimit,
            text(
                StatusCode::INTERNAL_SERVER_ERROR,
                "500 - the evaluation exceeded the memory limit\n",
            ),
        ),
        ExecStatus::Failed(e) => {
            tracing::warn!(endpoint = %name, "evaluation failed: {e}");
            (
                Outcome::Error,
                text(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "500 - the evaluation failed\n",
                ),
            )
        }
    };
    (outcome, response, Some(result))
}

/// The response when no worker could be obtained: `404` for an endpoint
/// removed meanwhile, `500` for one whose image failed to build, `503` with
/// `Retry-After` when the queue wait limit ran out.
fn acquire_error<S: Spawner>(app: &App<S>, e: AcquireError) -> (Outcome, Response) {
    match e {
        AcquireError::UnknownEndpoint => (Outcome::Error, not_found()),
        AcquireError::Failed(_) => (
            Outcome::Unavailable,
            text(
                StatusCode::INTERNAL_SERVER_ERROR,
                "500 - the endpoint is not available (its image failed to build); see its status page\n",
            ),
        ),
        AcquireError::QueueTimeout => {
            let mut r = text(
                StatusCode::SERVICE_UNAVAILABLE,
                "503 - no Maxima process became available in time\n",
            );
            r.headers_mut().insert(
                header::RETRY_AFTER,
                HeaderValue::from(app.request_settings().retry_after.as_secs().max(1)),
            );
            (Outcome::QueueTimeout, r)
        }
    }
}

/// The goemaxima/MaximaPool zip: `OUTPUT` first, then each file as
/// `/<relative path>`. Stored, not compressed: plots are small and STACK
/// unpacks right away.
pub fn zip_output(output: &str, files: &[(String, Vec<u8>)]) -> zip::result::ZipResult<Vec<u8>> {
    use std::io::Write;
    let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let opts =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    w.start_file("OUTPUT", opts)?;
    w.write_all(output.as_bytes())?;
    for (name, bytes) in files {
        w.start_file(format!("/{name}"), opts)?;
        w.write_all(bytes)?;
    }
    Ok(w.finish()?.into_inner())
}

async fn endpoint_get<S: Spawner>(
    State(app): State<Arc<App<S>>>,
    Path(name): Path<String>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Response {
    let Some(info) = app.endpoint(&name) else {
        return not_found();
    };
    if let Some(r) = authorize(&app, &info, &name, &headers).await {
        app.metrics.endpoint(&name).count(Outcome::Unauthorized);
        return r;
    }
    let q = form(b"", query.as_deref());
    if q.get("health").is_some_and(|v| v == "1") {
        return health(&app, &name).await;
    }
    let status = app.pool.status();
    let pool = status.endpoints.iter().find(|e| e.name == name);
    let body = json!({
        "name": name,
        "state": pool.map(|p| p.state).unwrap_or("unknown"),
        "error": info.error,
        "warnings": info.warnings,
        "building_since_unix": info.building_since_unix,
        "image": info.image,
        "max_request_timeout_ms": info.max_request_timeout.as_millis() as u64,
        "authentication": info.auth.is_some(),
        "pool": pool,
        "requests": app.metrics.endpoint(&name).summary(),
        "startups": startups_json(&app, &name, pool),
        "server": {
            "version": app.server.version,
            "isolation": layers_json(&app.server.isolation),
        },
    });
    page(&headers, &q, &format!("MaximaPool /{name}/"), body, None)
}

async fn health<S: Spawner>(app: &App<S>, name: &str) -> Response {
    let m = app.metrics.endpoint(name);
    let req = ExecRequest {
        input: health_input(),
        timeout: HEALTH_TIMEOUT,
        url_base: None,
    };
    let lease = match app.pool.acquire(name).await {
        Ok(l) => l,
        Err(e) => {
            m.health_failed
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return acquire_error(app, e).1;
        }
    };
    let r = lease.execute(req).await;
    if r.status == ExecStatus::Completed && r.output.contains(HEALTH_MARKER) {
        m.health_ok
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        text(StatusCode::OK, r.output)
    } else {
        m.health_failed
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        tracing::warn!(endpoint = %name, status = ?r.status, "health check failed");
        text(
            StatusCode::INTERNAL_SERVER_ERROR,
            "500 - health check failed\n",
        )
    }
}

/// An endpoint's worker startups for its status page: the moving average,
/// and the startup times by how many startups ran at once.
fn startups_json<S: Spawner>(
    app: &App<S>,
    name: &str,
    pool: Option<&mp_pool::pool::EndpointStatus>,
) -> Value {
    let by_parallel: serde_json::Map<String, Value> = app
        .pool
        .startup_histograms()
        .into_iter()
        .filter(|(n, _)| n == name)
        .flat_map(|(_, hs)| {
            hs.iter()
                .enumerate()
                .filter(|(_, h)| h.count() > 0)
                .map(|(i, h)| ((i + 1).to_string(), h.summary()))
                .collect::<Vec<_>>()
        })
        .collect();
    json!({
        "moving_average_seconds": pool.and_then(|p| p.startup_seconds),
        "by_parallel_startups": by_parallel,
    })
}

fn layers_json(layers: &[(&'static str, bool)]) -> Value {
    Value::Object(
        layers
            .iter()
            .map(|(k, v)| (k.to_string(), Value::Bool(*v)))
            .collect(),
    )
}

/// The overview: server, pool and endpoints. Without `show_protected`,
/// endpoints with authentication only show their name and state. Also
/// returns the endpoint names.
pub fn overview_json<S: Spawner>(app: &App<S>, show_protected: bool) -> (Value, Vec<String>) {
    let status = app.pool.status();
    let infos = app.endpoints.read().expect("endpoints lock").clone();
    let mut names: Vec<String> = infos.keys().cloned().collect();
    names.sort();
    let endpoints: Vec<Value> = names
        .iter()
        .map(|n| {
            let info = &infos[n];
            let p = status.endpoints.iter().find(|e| &e.name == n);
            let state = p.map(|p| p.state).unwrap_or("unknown");
            if info.auth.is_some() && !show_protected {
                // Protected endpoints only show that they exist.
                json!({"name": n, "state": state, "authentication": true})
            } else {
                let mut v = json!({
                    "name": n,
                    "state": state,
                    "authentication": info.auth.is_some(),
                    "maxima": info.image.as_ref().map(|i| format!("{} ({})", i.maxima_version, i.lisp)),
                    "stack": info.image.as_ref().map(|i| i.stack_library_version.clone()),
                    "spawner": info.image.as_ref().map(|i| i.spawner.clone()),
                    "ready": p.map(|p| p.ready),
                    "in_use": p.map(|p| p.in_use),
                    "waiting": p.map(|p| p.waiting),
                    "requests_per_second": p.map(|p| (p.requests_per_second * 100.0).round() / 100.0),
                });
                if show_protected {
                    v["error"] = json!(info.error);
                    v["image"] = json!(info.image);
                    v["pool"] = json!(p);
                }
                v
            }
        })
        .collect();
    let body = json!({
        "server": {
            "version": app.server.version,
            "started_unix": app.server.started_unix,
            "isolation": layers_json(&app.server.isolation),
            "capabilities": app.server.capabilities,
            "warnings": app.server.warnings,
        },
        "pool": {
            "parallel_startup_limit": status.parallel_limit,
            "parallel_startup_limit_calibrated": status.calibrated_limit,
            "server_cpu_seconds": crate::metrics::server_cpu().map(|c| serde_json::json!({
                "user": c.user,
                "system": c.system,
                "threads": c.threads,
            })),
            "startup_phases": app
                .pool
                .spawner()
                .startup_phases()
                .into_iter()
                .filter(|(_, h)| h.count() > 0)
                .map(|(p, h)| (p.to_string(), h.summary()))
                .collect::<serde_json::Map<_, _>>(),
            "cpus": std::thread::available_parallelism().map(|n| n.get()).ok(),
            "load_average": std::fs::read_to_string("/proc/loadavg")
                .ok()
                .map(|l| l.split_whitespace().take(3).collect::<Vec<_>>().join(" ")),
            "calibrating": status.calibrating,
            "starting": status.starting,
            "available_memory": status.available_memory,
            "pooled_memory": status.pooled_memory,
            "pooled_budget": status.pooled_budget,
            "floors_unmet": status.floors_unmet,
        },
        "endpoints": endpoints,
    });
    (body, names)
}

async fn overview<S: Spawner>(
    State(app): State<Arc<App<S>>>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Response {
    let q = form(b"", query.as_deref());
    let (body, links) = overview_json(&app, false);
    page(&headers, &q, "MaximaPool", body, Some(&links))
}

async fn readyz<S: Spawner>(State(app): State<Arc<App<S>>>) -> Response {
    let status = app.pool.status();
    let not_ready: Vec<String> = status
        .endpoints
        .iter()
        .filter(|e| e.state != "ready")
        .map(|e| format!("{}: {}", e.name, e.state))
        .collect();
    if status.endpoints.is_empty() {
        text(StatusCode::SERVICE_UNAVAILABLE, "no endpoints\n")
    } else if not_ready.is_empty() {
        text(StatusCode::OK, "ready\n")
    } else {
        text(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("{}\n", not_ready.join("\n")),
        )
    }
}

async fn metrics<S: Spawner>(State(app): State<Arc<App<S>>>) -> Response {
    let body = app.metrics.render(
        &app.pool.status(),
        &app.pool.startup_histograms(),
        &app.pool.spawner().startup_phases(),
        &app.server.isolation,
    );
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        body,
    )
        .into_response()
}

/// JSON when asked for, else the same data as HTML.
fn page(
    headers: &HeaderMap,
    q: &HashMap<String, String>,
    title: &str,
    body: Value,
    links: Option<&[String]>,
) -> Response {
    let wants_json = q.get("format").is_some_and(|f| f == "json")
        || headers
            .get(header::ACCEPT)
            .and_then(|a| a.to_str().ok())
            .is_some_and(|a| a.contains("application/json"));
    if wants_json {
        return axum::Json(body).into_response();
    }
    let mut html = format!(
        "<!DOCTYPE html>\n<html><head><meta charset=\"utf-8\"><title>{t}</title>\
         <style>body{{font-family:sans-serif;margin:2em}}table{{border-collapse:collapse}}\
         td,th{{border:1px solid #ccc;padding:.2em .5em;text-align:left;vertical-align:top}}\
         th{{background:#f4f4f4}}</style></head><body><h1>{t}</h1>",
        t = esc(title)
    );
    if let Some(links) = links.filter(|l| !l.is_empty()) {
        html.push_str("<p>Endpoints: ");
        let l: Vec<String> = links
            .iter()
            .map(|n| format!("<a href=\"/{0}/\">/{0}/</a>", esc(n)))
            .collect();
        html.push_str(&l.join(", "));
        html.push_str("</p>");
    }
    render_value(&mut html, &body);
    html.push_str("<p><a href=\"?format=json\">JSON</a></p></body></html>\n");
    ([(header::CONTENT_TYPE, "text/html;charset=UTF-8")], html).into_response()
}

fn render_value(out: &mut String, v: &Value) {
    match v {
        Value::Object(map) => {
            out.push_str("<table>");
            for (k, v) in map {
                out.push_str(&format!("<tr><th>{}</th><td>", esc(k)));
                render_value(out, v);
                out.push_str("</td></tr>");
            }
            out.push_str("</table>");
        }
        Value::Array(items) if items.iter().all(Value::is_object) && !items.is_empty() => {
            let mut cols: Vec<String> = Vec::new();
            for i in items {
                for k in i.as_object().expect("object").keys() {
                    if !cols.contains(k) {
                        cols.push(k.clone());
                    }
                }
            }
            out.push_str("<table><tr>");
            for c in &cols {
                out.push_str(&format!("<th>{}</th>", esc(c)));
            }
            out.push_str("</tr>");
            for i in items {
                out.push_str("<tr>");
                for c in &cols {
                    out.push_str("<td>");
                    render_value(out, i.get(c).unwrap_or(&Value::Null));
                    out.push_str("</td>");
                }
                out.push_str("</tr>");
            }
            out.push_str("</table>");
        }
        Value::Array(items) => {
            let parts: Vec<String> = items
                .iter()
                .map(|i| {
                    let mut s = String::new();
                    render_value(&mut s, i);
                    s
                })
                .collect();
            out.push_str(&parts.join("<br>"));
        }
        Value::String(s) => out.push_str(&esc(s).replace('\n', "<br>")),
        Value::Null => out.push_str("&ndash;"),
        other => out.push_str(&esc(&other.to_string())),
    }
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeouts() {
        let d = Duration::from_secs(3);
        let max = Duration::from_secs(30);
        assert_eq!(parse_timeout(None, d, max), Ok(d));
        assert_eq!(parse_timeout(Some(""), d, max), Ok(d));
        assert_eq!(
            parse_timeout(Some("10000"), d, max),
            Ok(Duration::from_secs(10))
        );
        assert_eq!(
            parse_timeout(Some("2500.0"), d, max),
            Ok(Duration::from_millis(2500))
        );
        assert_eq!(parse_timeout(Some("999999"), d, max), Ok(max));
        assert!(parse_timeout(Some("-1"), d, max).is_err());
        assert!(parse_timeout(Some("ten"), d, max).is_err());
        assert!(parse_timeout(Some("NaN"), d, max).is_err());
    }

    #[test]
    fn form_body_first() {
        let f = form(
            b"input=1%2B1%3B&timeout=5000&input=x",
            Some("timeout=1&health=1"),
        );
        assert_eq!(f["input"], "1+1;");
        assert_eq!(f["timeout"], "5000");
        assert_eq!(f["health"], "1");
    }

    #[test]
    fn html_escapes() {
        let mut s = String::new();
        render_value(&mut s, &json!({"a<": "<b>"}));
        assert!(!s.contains("<b>"));
        assert!(s.contains("&lt;b&gt;"));
    }
}
