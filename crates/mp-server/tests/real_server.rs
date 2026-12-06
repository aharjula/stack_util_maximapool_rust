// SPDX-License-Identifier: GPL-3.0-or-later
//! `maximapool serve` end to end: the real binary, a real Maxima, and
//! requests built the way STACK's PHP connector builds them.
//!
//! Ignored by default because the image build takes a while. Run with
//! `cargo test -p mp-server --test real_server -- --ignored --nocapture`.
//! `MP_TEST_MAXIMA` selects the binary (default: `maxima` from PATH) and
//! `MP_TEST_STACK` the STACK source tree (default: ../moodle-qtype_stack).
//! Isolation is switched off, so it runs as any user.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        // SIGTERM for a graceful stop, then make sure.
        unsafe { libc::kill(self.0.id() as i32, libc::SIGTERM) };
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(10) {
            if self.0.try_wait().ok().flatten().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.0.kill();
    }
}

struct Response {
    status: u16,
    headers: String,
    body: Vec<u8>,
}

fn request(addr: SocketAddr, method: &str, path: &str, body: &str) -> Response {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(120))).unwrap();
    write!(
        s,
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nAccept: */*\r\n\
         Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).unwrap();
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("header end");
    let headers = String::from_utf8_lossy(&raw[..split]).into_owned();
    let status = headers.split(' ').nth(1).unwrap().parse().unwrap();
    let mut body = raw[split + 4..].to_vec();
    if headers
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        body = dechunk(&body);
    }
    Response {
        status,
        headers,
        body,
    }
}

fn dechunk(mut b: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let line_end = b.windows(2).position(|w| w == b"\r\n").unwrap();
        let n =
            usize::from_str_radix(std::str::from_utf8(&b[..line_end]).unwrap().trim(), 16).unwrap();
        if n == 0 {
            return out;
        }
        out.extend_from_slice(&b[line_end + 2..line_end + 2 + n]);
        b = &b[line_end + 2 + n + 2..];
    }
}

fn stack_body(input: &str, timeout_ms: u32, ploturlbase: &str) -> String {
    let enc = |s: &str| form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
    format!(
        "input={}&timeout={timeout_ms}&ploturlbase={}&version=2024072400",
        enc(input),
        if ploturlbase == "!ploturl!" {
            ploturlbase.to_string()
        } else {
            enc(ploturlbase)
        }
    )
}

/// A running server with one endpoint, `stack`.
struct Running {
    root: tempfile::TempDir,
    addr: SocketAddr,
    config: PathBuf,
    _server: Server,
}

fn start() -> Running {
    let maxima = std::env::var_os("MP_TEST_MAXIMA")
        .map(PathBuf::from)
        .or_else(|| {
            mp_config::binaries::find_in_path("maxima", std::env::var_os("PATH").as_deref())
        })
        .expect("no maxima");
    let stack = std::env::var_os("MP_TEST_STACK")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../../moodle-qtype_stack"
            ))
        });
    let root = tempfile::tempdir().unwrap();
    let ep = root.path().join("endpoints/stack");
    std::fs::create_dir_all(&ep).unwrap();
    std::os::unix::fs::symlink(&stack, ep.join("stack")).unwrap();
    std::fs::copy(
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../mp-maxima/tests/fixtures/maximalocal-server.mac"
        ),
        ep.join("maximalocal.mac"),
    )
    .unwrap();
    // A free port.
    let addr = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let config = root.path().join("maximapool.toml");
    std::fs::write(
        &config,
        format!(
            "listen = \"{addr}\"\nendpoints_dir = \"endpoints\"\nstate_dir = \"state\"\n\
             tmp_dir = \"tmp\"\nadmin_socket = \"admin.sock\"\n\
             [[maxima]]\npath = \"{}\"\n[pool]\ndefault_floor = 2\n\
             [isolation]\nseparate_uids = false\nmount_namespace = false\npid_namespace = false\n\
             ipc_namespace = false\nuts_namespace = false\nnet_namespace = false\n\
             seccomp = false\ncgroups = false\n",
            maxima.display()
        ),
    )
    .unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_maximapool"))
        .arg("-c")
        .arg(&config)
        .arg("serve")
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let server = Server(child);
    let t0 = Instant::now();
    while TcpStream::connect(addr).is_err() {
        assert!(
            t0.elapsed() < Duration::from_secs(10),
            "the port did not open"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    Running {
        root,
        addr,
        config,
        _server: server,
    }
}

#[test]
#[ignore = "needs a real Maxima and takes a while"]
fn serves_stack_requests() {
    let running = start();
    let addr = running.addr;
    let t0 = Instant::now();

    // Sent before the image is ready: it queues and is answered.
    let r = request(
        addr,
        "POST",
        "/stack",
        &stack_body("x:6*7;", 10_000, "!ploturl!"),
    );
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
    assert!(
        r.headers.contains("text/plain;charset=UTF-8"),
        "{}",
        r.headers
    );
    assert!(String::from_utf8_lossy(&r.body).contains("42"));
    eprintln!("first answer after {:?}", t0.elapsed());

    let r = request(
        addr,
        "POST",
        "/stack/",
        &stack_body("p:plot(x^2,[x,-1,1]);", 10_000, "https://m.example/plots/"),
    );
    assert_eq!(r.status, 200);
    assert!(r.headers.contains("application/zip"), "{}", r.headers);
    let mut z = zip::ZipArchive::new(std::io::Cursor::new(r.body)).unwrap();
    assert_eq!(z.by_index_raw(0).unwrap().name(), "OUTPUT");
    let plot = z.by_index_raw(1).unwrap().name().to_string();
    assert!(
        plot.starts_with("/stackplot") && plot.ends_with(".svg"),
        "{plot}"
    );
    let mut out = String::new();
    z.by_index(0).unwrap().read_to_string(&mut out).unwrap();
    assert!(
        out.contains(&format!("https://m.example/plots{plot}")),
        "{out}"
    );

    let r = request(
        addr,
        "POST",
        "/stack",
        &stack_body(
            "print(\"before\")$ for i:1 while true do i:i+1;",
            1500,
            "!ploturl!",
        ),
    );
    assert_eq!(r.status, 416);
    assert!(String::from_utf8_lossy(&r.body).contains("before"));

    let r = request(addr, "GET", "/stack?health=1", "");
    assert_eq!(r.status, 200);
    assert_eq!(request(addr, "GET", "/readyz", "").status, 200);
    let m = request(addr, "GET", "/metrics", "");
    assert!(
        String::from_utf8_lossy(&m.body)
            .contains("maximapool_requests_total{endpoint=\"stack\",outcome=\"ok\"} 2")
    );
    assert_eq!(
        request(addr, "POST", "/nope", &stack_body("1;", 1000, "!ploturl!")).status,
        404
    );
}

/// `maximapool reload` through the admin socket: exit code and output.
fn reload(config: &std::path::Path, args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_maximapool"))
        .arg("-c")
        .arg(config)
        .arg("reload")
        .args(args)
        .output()
        .unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

#[test]
#[ignore = "needs a real Maxima and takes a while"]
fn reloads() {
    let r = start();
    let (addr, config) = (r.addr, &r.config);
    let ep = r.root.path().join("endpoints/stack");
    let ask =
        |path: &str| request(addr, "POST", path, &stack_body("1+1;", 5000, "!ploturl!")).status;
    // The first request waits for the startup build.
    assert_eq!(ask("/stack"), 200);

    let (ok, out) = reload(config, &[]);
    assert!(ok && out.contains("/stack/: unchanged"), "{out}");

    std::fs::write(ep.join("endpoint.toml"), "floor = 3\n").unwrap();
    let (ok, out) = reload(config, &["stack"]);
    assert!(ok && out.contains("/stack/: settings-updated"), "{out}");

    let ml = std::fs::read_to_string(ep.join("maximalocal.mac")).unwrap();
    std::fs::write(ep.join("maximalocal.mac"), format!("{ml}\n/* changed */\n")).unwrap();
    let (ok, out) = reload(config, &["stack"]);
    assert!(
        ok && out.contains("/stack/: rebuilding") && out.contains("ready (built"),
        "{out}"
    );
    assert_eq!(ask("/stack"), 200);

    // Fail closed: a broken source stops the endpoint at once.
    std::fs::write(
        ep.join("maximalocal.mac"),
        format!("{ml}\nx : : ) broken(\n"),
    )
    .unwrap();
    let (ok, out) = reload(config, &["stack"]);
    assert!(!ok && out.contains("/stack/: FAILED"), "{out}");
    assert_eq!(ask("/stack"), 500);

    // Added and removed endpoints; an unknown name.
    std::fs::write(ep.join("maximalocal.mac"), &ml).unwrap();
    let extra = r.root.path().join("endpoints/extra");
    std::fs::create_dir_all(&extra).unwrap();
    std::os::unix::fs::symlink(
        std::fs::read_link(ep.join("stack")).unwrap(),
        extra.join("stack"),
    )
    .unwrap();
    std::fs::write(extra.join("maximalocal.mac"), &ml).unwrap();
    let (ok, out) = reload(config, &[]);
    assert!(ok && out.contains("/extra/: added"), "{out}");
    assert_eq!(ask("/extra"), 200);
    assert_eq!(ask("/stack"), 200);
    std::fs::remove_dir_all(&extra).unwrap();
    let (ok, out) = reload(config, &[]);
    assert!(ok && out.contains("/extra/: removed"), "{out}");
    assert_eq!(ask("/extra"), 404);
    let (ok, out) = reload(config, &["nope"]);
    assert!(!ok && out.contains("no endpoint named 'nope'"), "{out}");

    // A setting that needs a restart fails the reload but changes nothing.
    let text = std::fs::read_to_string(config).unwrap();
    std::fs::write(
        config,
        text.replace("tmp_dir = \"tmp\"", "tmp_dir = \"tmp2\""),
    )
    .unwrap();
    let (ok, out) = reload(config, &[]);
    assert!(
        !ok && out.contains("only take effect at a restart") && out.contains("tmp_dir"),
        "{out}"
    );
    assert_eq!(ask("/stack"), 200);

    let status = Command::new(env!("CARGO_BIN_EXE_maximapool"))
        .arg("-c")
        .arg(config)
        .args(["status", "--json"])
        .output()
        .unwrap();
    assert!(status.status.success());
    let v: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(v["endpoints"][0]["name"], "stack");
    assert_eq!(v["endpoints"][0]["state"], "ready");
}
