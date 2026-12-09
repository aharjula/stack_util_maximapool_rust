// SPDX-License-Identifier: GPL-3.0-or-later
//! The HTTP protocol as STACK and goemaxima's clients use it, against the
//! real router with a fake spawner.

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Request, StatusCode, header};
use base64::Engine;
use http_body_util::BodyExt;
use mp_pool::memory::MemoryProbe;
use mp_pool::pool::Calibration;
use mp_pool::{
    ExecRequest, ExecResult, ExecStatus, Pool, PoolSettings, SpawnError, Spawner, Worker,
};
use mp_server::app::{App, EndpointInfo, ImageInfo, RequestSettings, ServerInfo};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tower::ServiceExt;

#[derive(Clone, Default)]
struct Fake {
    last: Arc<Mutex<Option<ExecRequest>>>,
}

struct FakeWorker {
    last: Arc<Mutex<Option<ExecRequest>>>,
}

impl Worker for FakeWorker {
    async fn execute(self, req: ExecRequest) -> ExecResult {
        *self.last.lock().unwrap() = Some(req.clone());
        let done = |output: String| ExecResult {
            status: ExecStatus::Completed,
            output,
            files: Vec::new(),
        };
        let i = req.input.as_str();
        if i.contains("LOOP") {
            ExecResult {
                status: ExecStatus::TimedOut,
                output: "partial output".into(),
                files: Vec::new(),
            }
        } else if i.contains("PLOT") {
            ExecResult {
                status: ExecStatus::Completed,
                output: "with plots".into(),
                files: vec![
                    ("stackplot-1.svg".into(), b"<svg/>".to_vec()),
                    ("stackplot-2.png".into(), vec![0x89, b'P', b'N', b'G']),
                ],
            }
        } else if i.contains("OOM") {
            ExecResult {
                status: ExecStatus::MemoryLimit,
                output: String::new(),
                files: Vec::new(),
            }
        } else if i.contains("FAIL") {
            ExecResult {
                status: ExecStatus::Failed("boom".into()),
                output: String::new(),
                files: Vec::new(),
            }
        } else if i.contains("healthcheck") {
            done("\"healthcheck successful\" \n".into())
        } else {
            done(format!("evaluated: {i}"))
        }
    }
    fn memory_bytes(&self) -> Option<u64> {
        Some(1 << 20)
    }
}

impl Spawner for Fake {
    type Image = String;
    type Worker = FakeWorker;
    async fn spawn(&self, _: &str, _: &String) -> Result<FakeWorker, SpawnError> {
        Ok(FakeWorker {
            last: self.last.clone(),
        })
    }
}

struct Plenty;
impl MemoryProbe for Plenty {
    fn available(&self) -> u64 {
        1 << 36
    }
}

fn image_info() -> ImageInfo {
    ImageInfo {
        maxima_version: "5.47.0".into(),
        lisp: "sbcl".into(),
        lisp_version: "2.3".into(),
        stack_library_version: "2024072400".into(),
        libraries: vec!["stats".into()],
        built_at_unix: 0,
        build_seconds: 1.0,
        fingerprint: "f".into(),
        spawner: "exec".into(),
    }
}

struct Setup {
    router: Router,
    app: Arc<App<Fake>>,
    fake: Fake,
}

fn setup() -> Setup {
    let fake = Fake::default();
    let settings = PoolSettings {
        pooled_memory_share: 0.5,
        default_floor: 2,
        ready_max_age: Duration::from_secs(3600),
        queue_wait_limit: Duration::from_secs(5),
        tick: Duration::from_millis(50),
        memory_sample_every: Duration::from_secs(1),
        default_worker_memory: 1 << 20,
        calibration: Calibration::Fixed(4),
        calibration_file: None,
    };
    let pool = Pool::new(fake.clone(), Arc::new(Plenty), settings);
    let app = Arc::new(App::new(
        pool,
        RequestSettings {
            default_timeout: Duration::from_secs(3),
            retry_after: Duration::from_secs(10),
            max_body: 1 << 20,
        },
        ServerInfo::new(vec![("seccomp", true)], vec![], vec![]),
        None,
    ));
    let info = EndpointInfo {
        max_request_timeout: Duration::from_secs(30),
        ..EndpointInfo::default()
    };
    app.endpoint_building("stack", info.clone(), None);
    app.endpoint_ready("stack", "img".into(), image_info(), None, vec![]);
    Setup {
        router: mp_server::http::router(app.clone()),
        app,
        fake,
    }
}

/// The body STACK's `connector.server.class.php` sends.
fn stack_body(input: &str, timeout_ms: &str, ploturlbase: &str) -> String {
    let enc = |s: &str| form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
    format!(
        "input={}&timeout={timeout_ms}&ploturlbase={ploturlbase}&version=2024072400",
        enc(input)
    )
}

fn post(path: &str, body: String) -> Request<Body> {
    Request::post(path)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(body))
        .unwrap()
}

fn get(path: &str) -> Request<Body> {
    Request::get(path).body(Body::empty()).unwrap()
}

async fn call(r: &Router, req: Request<Body>) -> (StatusCode, HeaderMap, Bytes) {
    let resp = r.clone().oneshot(req).await.unwrap();
    let (parts, body) = resp.into_parts();
    (
        parts.status,
        parts.headers,
        body.collect().await.unwrap().to_bytes(),
    )
}

fn ctype(h: &HeaderMap) -> &str {
    h.get(header::CONTENT_TYPE).unwrap().to_str().unwrap()
}

#[tokio::test]
async fn stack_request_gives_text() {
    let s = setup();
    let input = "cab:block([],print(\"[TimeStamp= [ 0 ], Locals= [ 0=[ error= [\"), x:1+1);";
    let (st, h, body) = call(
        &s.router,
        post("/stack", stack_body(input, "10000", "!ploturl!")),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(ctype(&h), "text/plain;charset=UTF-8");
    assert_eq!(body, format!("evaluated: {input}").as_bytes());
    let last = s.fake.last.lock().unwrap().clone().unwrap();
    assert_eq!(last.timeout, Duration::from_secs(10));
    assert_eq!(
        last.url_base, None,
        "the !ploturl! placeholder sets no URL_BASE"
    );
}

#[tokio::test]
async fn trailing_slash_url_base_and_timeouts() {
    let s = setup();
    let (st, _, _) = call(
        &s.router,
        post(
            "/stack/",
            stack_body("1;", "999999", "https%3A%2F%2Fx%2Fplots%2F"),
        ),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let last = s.fake.last.lock().unwrap().clone().unwrap();
    assert_eq!(last.url_base.as_deref(), Some("https://x/plots/"));
    assert_eq!(last.timeout, Duration::from_secs(30), "capped");

    let (st, _, _) = call(&s.router, post("/stack", "input=1%3B".into())).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        s.fake.last.lock().unwrap().as_ref().unwrap().timeout,
        Duration::from_secs(3),
        "default"
    );

    let (st, _, _) = call(
        &s.router,
        post("/stack", stack_body("1;", "2500.0", "!ploturl!")),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        s.fake.last.lock().unwrap().as_ref().unwrap().timeout,
        Duration::from_millis(2500)
    );

    let (st, _, _) = call(
        &s.router,
        post("/stack", stack_body("1;", "soon", "!ploturl!")),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, _, _) = call(&s.router, post("/stack", "timeout=1000".into())).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "no input");
}

#[tokio::test]
async fn plots_give_a_zip_with_output_first() {
    let s = setup();
    let (st, h, body) = call(
        &s.router,
        post("/stack", stack_body("PLOT", "3000", "!ploturl!")),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(ctype(&h), "application/zip");
    let mut z = zip::ZipArchive::new(std::io::Cursor::new(body.to_vec())).unwrap();
    let names: Vec<String> = (0..z.len())
        .map(|i| z.by_index_raw(i).unwrap().name().to_string())
        .collect();
    assert_eq!(names, ["OUTPUT", "/stackplot-1.svg", "/stackplot-2.png"]);
    let mut out = String::new();
    std::io::Read::read_to_string(&mut z.by_index(0).unwrap(), &mut out).unwrap();
    assert_eq!(out, "with plots");
}

#[tokio::test]
async fn timeouts_errors_and_unknown_endpoints() {
    let s = setup();
    let (st, h, body) = call(
        &s.router,
        post("/stack", stack_body("LOOP", "1000", "!ploturl!")),
    )
    .await;
    assert_eq!(st, StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(ctype(&h), "text/plain;charset=UTF-8");
    assert_eq!(body, "partial output");

    for input in ["OOM", "FAIL"] {
        let (st, _, _) = call(
            &s.router,
            post("/stack", stack_body(input, "1000", "!ploturl!")),
        )
        .await;
        assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR, "{input}");
    }
    let (st, _, _) = call(
        &s.router,
        post("/nope", stack_body("1;", "1000", "!ploturl!")),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

#[tokio::test(start_paused = true)]
async fn building_queues_then_failed_gives_500() {
    let s = setup();
    s.app
        .endpoint_building("new", EndpointInfo::default(), None);
    // Still building after the queue wait limit: 503 with Retry-After.
    let (st, h, _) = call(
        &s.router,
        post("/new", stack_body("1;", "1000", "!ploturl!")),
    )
    .await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(h.get(header::RETRY_AFTER).unwrap(), "10");

    // A queued request is served when the image arrives.
    let r = s.router.clone();
    let queued = tokio::spawn(async move { call(&r, post("/new", "input=1%3B".into())).await.0 });
    tokio::time::sleep(Duration::from_secs(1)).await;
    s.app
        .endpoint_ready("new", "img".into(), image_info(), None, vec![]);
    assert_eq!(queued.await.unwrap(), StatusCode::OK);

    // A failed rebuild fails queued and new requests at once (fail closed).
    s.app
        .endpoint_building("new", EndpointInfo::default(), None);
    let r = s.router.clone();
    let queued = tokio::spawn(async move { call(&r, post("/new", "input=1%3B".into())).await.0 });
    tokio::time::sleep(Duration::from_secs(1)).await;
    s.app.endpoint_failed("new", "build broke".into(), vec![]);
    assert_eq!(queued.await.unwrap(), StatusCode::INTERNAL_SERVER_ERROR);
    let (st, _, body) = call(&s.router, post("/new", "input=1%3B".into())).await;
    assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        !String::from_utf8_lossy(&body).contains("build broke"),
        "no details to clients"
    );

    // Readiness reflects the failed endpoint.
    let (st, _, body) = call(&s.router, get("/readyz")).await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    assert!(String::from_utf8_lossy(&body).contains("new: failed"));
    s.app.remove_endpoint("new");
    assert_eq!(call(&s.router, get("/readyz")).await.0, StatusCode::OK);
}

#[tokio::test]
async fn basic_auth() {
    let s = setup();
    let hash = bcrypt::hash("pw", 4).unwrap();
    let info = EndpointInfo {
        auth: Some(BTreeMap::from([("stack".to_string(), hash)])),
        max_request_timeout: Duration::from_secs(30),
        ..EndpointInfo::default()
    };
    s.app.endpoint_building("locked", info, None);
    s.app
        .endpoint_ready("locked", "img".into(), image_info(), None, vec![]);

    let body = || stack_body("1;", "1000", "!ploturl!");
    let (st, h, _) = call(&s.router, post("/locked", body())).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    // curl's CURLAUTH_ANY needs the challenge to pick Basic.
    assert!(
        h.get(header::WWW_AUTHENTICATE)
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("Basic realm=")
    );

    let with = |user: &str, pw: &str| {
        let mut r = post("/locked", body());
        let v = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pw}"));
        r.headers_mut()
            .insert(header::AUTHORIZATION, format!("Basic {v}").parse().unwrap());
        r
    };
    assert_eq!(
        call(&s.router, with("stack", "wrong")).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(call(&s.router, with("stack", "pw")).await.0, StatusCode::OK);
    assert_eq!(
        call(&s.router, get("/locked/")).await.0,
        StatusCode::UNAUTHORIZED,
        "status page too"
    );

    // The overview shows only the name and state of a protected endpoint.
    let (_, _, body) = call(&s.router, get("/?format=json")).await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let locked = v["endpoints"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["name"] == "locked")
        .unwrap();
    assert_eq!(locked.as_object().unwrap().len(), 3, "{locked}");
}

#[tokio::test]
async fn pages_health_and_metrics() {
    let s = setup();
    let (st, h, body) = call(&s.router, get("/stack/?health=1")).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(ctype(&h), "text/plain;charset=UTF-8");
    assert!(String::from_utf8_lossy(&body).contains("healthcheck successful"));
    let health_input = s.fake.last.lock().unwrap().clone().unwrap().input;
    assert!(
        health_input.contains("MAXIMAPOOL_WORK_DIR()"),
        "{health_input}"
    );
    // goemaxima's URL form without the slash works too.
    assert_eq!(
        call(&s.router, get("/stack?health=1")).await.0,
        StatusCode::OK
    );

    let (st, h, body) = call(&s.router, get("/stack/")).await;
    assert_eq!(st, StatusCode::OK);
    assert!(ctype(&h).starts_with("text/html"));
    assert!(String::from_utf8_lossy(&body).contains("5.47.0"));

    let mut r = get("/stack/");
    r.headers_mut()
        .insert(header::ACCEPT, "application/json".parse().unwrap());
    let (_, h, body) = call(&s.router, r).await;
    assert!(ctype(&h).starts_with("application/json"));
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["state"], "ready");
    assert_eq!(v["image"]["lisp"], "sbcl");

    let (st, _, body) = call(&s.router, get("/")).await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&body).contains("href=\"/stack/\""));

    call(
        &s.router,
        post("/stack", stack_body("1;", "1000", "!ploturl!")),
    )
    .await;
    call(
        &s.router,
        post("/stack", stack_body("LOOP", "1000", "!ploturl!")),
    )
    .await;
    let (st, h, body) = call(&s.router, get("/metrics")).await;
    assert_eq!(st, StatusCode::OK);
    assert!(ctype(&h).starts_with("text/plain; version=0.0.4"));
    let m = String::from_utf8_lossy(&body);
    for line in [
        "maximapool_requests_total{endpoint=\"stack\",outcome=\"ok\"} 1",
        "maximapool_requests_total{endpoint=\"stack\",outcome=\"timeout\"} 1",
        "maximapool_health_checks_total{endpoint=\"stack\",result=\"ok\"} 2",
        "maximapool_execution_seconds_count{endpoint=\"stack\"} 2",
        "maximapool_execution_seconds_bucket{endpoint=\"stack\",le=\"0.005\"}",
        "maximapool_request_size_bytes_count{endpoint=\"stack\"} 2",
        "maximapool_request_size_bytes_bucket{endpoint=\"stack\",le=\"256\"} 2",
        "maximapool_response_size_bytes_count{endpoint=\"stack\"} 2",
        "maximapool_endpoint_ready{endpoint=\"stack\"} 1",
        "maximapool_worker_startup_seconds_count{endpoint=\"stack\",parallel=\"1\"}",
        "maximapool_parallel_startup_limit_calibrated 4",
        "maximapool_cpus ",
        "maximapool_load_average_1m ",
        "maximapool_server_cpu_seconds_total{mode=\"user\"} ",
        "maximapool_server_threads ",
        "maximapool_isolation_layer{layer=\"seccomp\"} 1",
    ] {
        assert!(m.contains(line), "missing {line}\n{m}");
    }
    // The endpoint page shows the same statistics.
    let (_, _, body) = call(&s.router, get("/stack/?format=json")).await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let r = &v["requests"];
    assert_eq!(r["outcomes"]["ok"], 1, "{r}");
    assert_eq!(r["outcomes"]["timeout"], 1, "{r}");
    assert_eq!(r["health_checks"]["ok"], 2, "{r}");
    assert_eq!(r["execution"]["count"], 2, "{r}");
    assert_eq!(r["execution"]["unit"], "seconds", "{r}");
    assert_eq!(r["request_size"]["count"], 2, "{r}");
    assert_eq!(r["request_size"]["p50"], 256, "{r}");
    assert!(r["request_size"]["max"].as_f64().unwrap() > 40.0, "{r}");
    assert_eq!(r["response_size"]["unit"], "bytes", "{r}");
    let su = &v["startups"];
    assert!(
        su["by_parallel_startups"]["1"]["count"].as_u64().unwrap() >= 1,
        "{su}"
    );
    assert!(su.get("moving_average_seconds").is_some(), "{su}");
    let (_, _, body) = call(&s.router, get("/?format=json")).await;
    let o: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(o["pool"]["parallel_startup_limit_calibrated"], 4, "{o}");
    assert_eq!(o["pool"]["parallel_startup_limit"], 4, "{o}");
    let (_, _, html) = call(&s.router, get("/stack/")).await;
    assert!(String::from_utf8_lossy(&html).contains("response_size"));
    assert_eq!(call(&s.router, get("/healthz")).await.0, StatusCode::OK);
    assert_eq!(call(&s.router, get("/readyz")).await.0, StatusCode::OK);
    assert_eq!(
        call(&s.router, get("/nope/")).await.0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn oversized_bodies_are_refused() {
    let s = setup();
    let big = "x".repeat(2 << 20);
    let (st, _, body) = call(
        &s.router,
        post("/stack", stack_body(&big, "1000", "!ploturl!")),
    )
    .await;
    assert_eq!(st, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(
        String::from_utf8_lossy(&body).contains("limits.max_request_body"),
        "{body:?}"
    );
    // Just under the limit is fine.
    let fits = "x".repeat((1 << 20) - 200);
    let (st, _, _) = call(
        &s.router,
        post("/stack", stack_body(&fits, "1000", "!ploturl!")),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    // A reload that raises the limit applies to the same router at once.
    s.app.set_request_settings(RequestSettings {
        max_body: 4 << 20,
        ..s.app.request_settings()
    });
    let (st, _, _) = call(
        &s.router,
        post("/stack", stack_body(&big, "1000", "!ploturl!")),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
}

#[test]
fn the_body_limit_defaults_to_2_mib_and_is_configurable() {
    let cfg: mp_config::GlobalConfig =
        mp_config::GlobalConfig::from_toml_str("", std::path::Path::new("/")).unwrap();
    assert_eq!(RequestSettings::from_config(&cfg).max_body, 2 << 20);
    let cfg: mp_config::GlobalConfig = mp_config::GlobalConfig::from_toml_str(
        "[limits]\nmax_request_body = \"10MiB\"\n",
        std::path::Path::new("/"),
    )
    .unwrap();
    assert_eq!(RequestSettings::from_config(&cfg).max_body, 10 << 20);
}
