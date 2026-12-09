// SPDX-License-Identifier: GPL-3.0-or-later
//! `maximapool serve` end to end: the real binary, a real Maxima, and
//! requests built the way STACK's PHP connector builds them.
//!
//! Ignored by default because the image build takes a while. Run with
//! `cargo test -p mp-server --test real_server -- --ignored --nocapture`.
//! `MP_TEST_MAXIMA` selects the binary (default: `maxima` from PATH) and
//! `MP_TEST_STACK` the STACK source tree (default: ../moodle-qtype_stack).
//! `MP_TEST_LISP` pins the endpoint's Lisp and `MP_TEST_SPAWNER` sets its
//! spawner ("fork", the default, or "exec").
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
    let mut endpoint_toml = String::new();
    if let Ok(lisp) = std::env::var("MP_TEST_LISP") {
        endpoint_toml.push_str(&format!("lisp = \"{lisp}\"\n"));
    }
    if let Ok(spawner) = std::env::var("MP_TEST_SPAWNER") {
        endpoint_toml.push_str(&format!("spawner = \"{spawner}\"\n"));
    }
    std::fs::write(ep.join("endpoint.toml"), endpoint_toml).unwrap();
    // The tests run in parallel. A port found free can be taken by another
    // test's server before ours binds it; ours then exits, and the port
    // answers, but not for us. So the server must still be running once the
    // port opens, or it is started again on another port.
    let config = root.path().join("maximapool.toml");
    let mut tries = 0;
    let (addr, server) = loop {
        let addr = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        std::fs::write(
            &config,
            format!(
                "listen = \"{addr}\"\nendpoints_dir = \"endpoints\"\nstate_dir = \"state\"\n\
             tmp_dir = \"tmp\"\nadmin_socket = \"admin.sock\"\n\
             [[maxima]]\npath = \"{}\"\n[pool]\ndefault_floor = 2\n\
             [isolation]\nseparate_uids = false\nmount_namespace = false\npid_namespace = false\n\
             ipc_namespace = false\nuts_namespace = false\nnet_namespace = false\n\
             seccomp = true\ncgroups = false\n",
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
        let mut server = Server(child);
        let t0 = Instant::now();
        // A connect to a free port in the ephemeral range can connect the
        // socket to itself; that is not the server.
        while !TcpStream::connect(addr).is_ok_and(|s| s.local_addr().ok() != Some(addr)) {
            assert!(
                t0.elapsed() < Duration::from_secs(10),
                "the port did not open"
            );
            if server.0.try_wait().unwrap().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        if server.0.try_wait().unwrap().is_none() {
            break (addr, server);
        }
        tries += 1;
        assert!(tries < 5, "the server exited at start {tries} times");
    };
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
    let m = String::from_utf8_lossy(&m.body);
    // The plot above ran under the seccomp filter, which denies socket():
    // neither Maxima nor gnuplot needs one.
    assert!(
        m.contains("maximapool_isolation_layer{layer=\"seccomp\"} 1"),
        "seccomp is not active"
    );
    assert!(m.contains("maximapool_requests_total{endpoint=\"stack\",outcome=\"ok\"} 2"));
    // Startups are timed step by step; forked ones down to the CPU.
    for phase in ["directory", "confine", "ready"] {
        assert!(
            m.contains(&format!(
                "maximapool_worker_startup_phase_seconds_count{{phase=\"{phase}\"}}"
            )),
            "{phase}"
        );
    }
    let forked = std::env::var("MP_TEST_SPAWNER").map_or(true, |s| s == "fork");
    assert_eq!(
        m.contains("maximapool_mother_cpu_seconds_total{endpoint=\"stack\",state=\"running\"}"),
        forked
    );
    // A few requests do not keep one mother busy: just the first.
    assert_eq!(
        m.contains("maximapool_mothers{endpoint=\"stack\"} 1"),
        forked
    );
    let detail = cfg!(feature = "startup-detail");
    for (phase, expected) in [
        ("mother_queue", forked),
        ("fork", forked),
        ("ready", true),
        ("on_cpu", forked && detail),
        ("waiting_for_cpu", forked && detail),
        ("blocked", forked && detail),
        ("child_threads", forked && detail),
        ("child_to_ready", forked && detail),
    ] {
        assert_eq!(
            m.contains(&format!(
                "maximapool_worker_startup_phase_seconds_count{{phase=\"{phase}\"}}"
            )),
            expected,
            "{phase}"
        );
    }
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

    // Added to the file, which may name the spawner under test.
    let toml = std::fs::read_to_string(ep.join("endpoint.toml")).unwrap();
    std::fs::write(ep.join("endpoint.toml"), format!("{toml}floor = 3\n")).unwrap();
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

/// A table of `rows` rows of `cols` integers, as Maxima and as numbers.
fn table(rows: usize, cols: usize, seed: u64) -> (String, Vec<Vec<u64>>) {
    let mut x = seed;
    let data: Vec<Vec<u64>> = (0..rows)
        .map(|_| {
            (0..cols)
                .map(|_| {
                    x = x
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    (x >> 33) % 100_000
                })
                .collect()
        })
        .collect();
    let text = format!(
        "[{}]",
        data.iter()
            .map(|r| format!(
                "[{}]",
                r.iter().map(u64::to_string).collect::<Vec<_>>().join(",")
            ))
            .collect::<Vec<_>>()
            .join(",")
    );
    (text, data)
}

/// Column sums and averages, as Maxima writes them in one-line form.
fn column_stats(data: &[Vec<u64>]) -> (String, String) {
    fn gcd(a: u64, b: u64) -> u64 {
        if b == 0 { a } else { gcd(b, a % b) }
    }
    let n = data.len() as u64;
    let sums: Vec<u64> = (0..data[0].len())
        .map(|c| data.iter().map(|r| r[c]).sum())
        .collect();
    let avgs: Vec<String> = sums
        .iter()
        .map(|&s| {
            let g = gcd(s, n);
            if n / g == 1 {
                (s / g).to_string()
            } else {
                format!("{}/{}", s / g, n / g)
            }
        })
        .collect();
    let list = |v: Vec<String>| format!("[{}]", v.join(","));
    (list(sums.iter().map(u64::to_string).collect()), list(avgs))
}

/// Inputs of tens to hundreds of kilobytes, larger than any pipe or read
/// buffer on the way: a table goes in, its column sums and averages and the
/// whole table come back. The output starts while the input has not all
/// been read yet (the second table follows the first table's echo), which
/// would deadlock a server that wrote all input before reading output.
#[test]
#[ignore = "needs a real Maxima and takes a while"]
fn large_payloads() {
    let running = start();
    let addr = running.addr;
    // Some image builds (GCL) take longer than a request waits in the queue.
    let t0 = Instant::now();
    while request(addr, "GET", "/readyz", "").status != 200 {
        assert!(t0.elapsed() < Duration::from_secs(900), "not ready");
        std::thread::sleep(Duration::from_millis(500));
    }
    let squash = |s: &str| s.chars().filter(|c| !c.is_whitespace()).collect::<String>();
    for (rows, cols) in [(200, 10), (2_000, 10), (4_000, 10)] {
        let (t1, d1) = table(rows, cols, 1);
        let (t2, d2) = table(rows / 2, cols, 2);
        let (sums1, avgs1) = column_stats(&d1);
        let (sums2, _) = column_stats(&d2);
        let input = format!(
            "T:{t1}$ S:T[1]$ for k:2 thru length(T) do S:S+T[k]$ \
             print(\"SUMS\", string(S))$ print(\"AVGS\", string(S/length(T)))$ \
             print(\"ECHO\", string(T), \"END\")$ \
             U:{t2}$ V:U[1]$ for k:2 thru length(U) do V:V+U[k]$ \
             print(\"USUMS\", string(V))$"
        );
        let t0 = Instant::now();
        let r = request(
            addr,
            "POST",
            "/stack",
            &stack_body(&input, 60_000, "!ploturl!"),
        );
        let out = String::from_utf8_lossy(&r.body).into_owned();
        eprintln!(
            "{rows}x{cols}: {} kB in, {} kB out, {} in {:?}",
            input.len() / 1024,
            out.len() / 1024,
            r.status,
            t0.elapsed()
        );
        assert_eq!(r.status, 200, "{}", &out[..out.len().min(2000)]);
        let flat = squash(&out);
        assert!(
            flat.contains(&format!("SUMS{sums1}")),
            "sums of {rows} rows"
        );
        assert!(
            flat.contains(&format!("AVGS{avgs1}")),
            "averages of {rows} rows"
        );
        assert!(
            flat.contains(&format!("ECHO{t1}END")),
            "the table back, {rows} rows"
        );
        assert!(flat.contains(&format!("USUMS{sums2}")), "the second table");
    }
}

/// STACK assumes a Maxima whose strings are Unicode and whose input and
/// output are UTF-8: five characters, one of them from outside Latin-1,
/// make a string of length five that comes back as it went in.
#[test]
#[ignore = "needs a real Maxima and takes a while"]
fn unicode_in_and_out() {
    let running = start();
    let addr = running.addr;
    let t0 = Instant::now();
    while request(addr, "GET", "/readyz", "").status != 200 {
        assert!(t0.elapsed() < Duration::from_secs(900), "not ready");
        std::thread::sleep(Duration::from_millis(500));
    }
    let input = "s:sconcat(\"äöũé\",unicode(8704))$ \
                 print(\"LEN\", slength(s), is(slength(s)=5))$ \
                 print(\"STR\", s, \"END\")$ print(\"CODE\", cint(charat(s,5)))$";
    let r = request(
        addr,
        "POST",
        "/stack",
        &stack_body(input, 10_000, "!ploturl!"),
    );
    let out = String::from_utf8_lossy(&r.body).into_owned();
    eprintln!("unicode: {} {:?}", r.status, out.trim());
    assert_eq!(r.status, 200);
    assert!(out.contains("LEN 5 true"), "{out}");
    assert!(out.contains("STR äöũé∀ END"), "{out}");
    assert!(out.contains("CODE 8704"), "{out}");
}
