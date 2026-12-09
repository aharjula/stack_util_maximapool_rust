// SPDX-License-Identifier: GPL-3.0-or-later
//! The exec and fork spawners and the pool against a real Maxima and STACK
//! checkout.
//!
//! Ignored by default because the image build takes minutes. Run with
//! `cargo test -p mp-pool --test real_exec -- --ignored --nocapture`.
//! The fork spawner needs an SBCL image; on another Lisp it falls back to
//! exec, which the fork test then reports and skips.
//! `MP_TEST_MAXIMA` selects the binary (default: `maxima` from PATH) and
//! `MP_TEST_STACK` the STACK source tree (default: ../moodle-qtype_stack).
//! `MP_TEST_LISP` picks the Lisp where the binary has several.
//! Runs without isolation, as the current user.

use mp_config::binaries::find_in_path;
use mp_config::discover_endpoints;
use mp_maxima::image::{BuildRequest, ensure_image};
use mp_maxima::probe::probe_binary;
use mp_maxima::select::select_installation;
use mp_maxima::stack_sources::supported_maxima_versions;
use mp_pool::exec::ExecSpawner;
use mp_pool::memory::SystemMemory;
use mp_pool::pool::Calibration;
use mp_pool::{ExecRequest, ExecStatus, Pool, PoolSettings, Spawner, Worker};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn req(input: &str, timeout_ms: u64) -> ExecRequest {
    ExecRequest {
        input: input.into(),
        timeout: Duration::from_millis(timeout_ms),
        url_base: Some("https://example.invalid/plots/".into()),
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a real Maxima and takes minutes"]
async fn exec_spawner_and_pool() {
    spawner_and_pool(false).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a real Maxima on SBCL and takes minutes"]
async fn fork_spawner_and_pool() {
    spawner_and_pool(true).await;
}

async fn spawner_and_pool(fork: bool) {
    let maxima = std::env::var_os("MP_TEST_MAXIMA")
        .map(PathBuf::from)
        .or_else(|| find_in_path("maxima", std::env::var_os("PATH").as_deref()))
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
    let ep = root.path().join("endpoints/test");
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
    if let Ok(lisp) = std::env::var("MP_TEST_LISP") {
        std::fs::write(ep.join("endpoint.toml"), format!("lisp = \"{lisp}\"\n")).unwrap();
    }
    let state = root.path().join("state");
    let tmp = root.path().join("tmp");
    std::fs::create_dir_all(&tmp).unwrap();

    let probe = probe_binary(
        &maxima,
        &tmp,
        Duration::from_secs(60),
        &mp_sandbox::NoIsolation,
    )
    .await;
    assert!(probe.errors.is_empty(), "{:?}", probe.errors);
    let d = discover_endpoints(&root.path().join("endpoints")).unwrap();
    let src = d.get("test").unwrap().outcome.clone().unwrap();
    let supported =
        supported_maxima_versions(&std::fs::read_to_string(&src.settings_php).unwrap()).unwrap();
    let probes = [probe];
    let install = select_installation(&probes, &supported, &src.config).unwrap();
    let built = ensure_image(&BuildRequest {
        source: &src,
        install,
        state_dir: &state,
        gnuplot: "gnuplot",
        build_timeout: Duration::from_secs(600),
        smoke_timeout: Duration::from_secs(60),
        force: false,
        isolation: &mp_sandbox::NoIsolation,
    })
    .await
    .outcome
    .unwrap_or_else(|e| panic!("{e} (log: {:?})", e.log));
    let manifest = built.manifest().clone();

    let spawner = ExecSpawner::new(
        tmp.clone(),
        Arc::new(mp_sandbox::NoIsolation),
        Duration::from_secs(60),
    );
    let image = spawner.image("test", manifest.clone(), fork);
    if fork && image.spawner() != "fork" {
        eprintln!("skipped: the image runs on {}, not SBCL", manifest.lisp);
        return;
    }

    // A plain evaluation, with a plot.
    let t0 = Instant::now();
    let w = spawner.spawn("test", &image).await.unwrap();
    eprintln!("startup {:?}, PSS {:?}", t0.elapsed(), w.memory_bytes());
    assert!(w.memory_bytes().is_some_and(|m| m > 1 << 20));
    let t0 = Instant::now();
    let r = w
        .execute(req(
            "a:6*7; print(sconcat(\"URL:\", URL_BASE))$ p:plot(x^3,[x,-1,1]);",
            10_000,
        ))
        .await;
    eprintln!("execute {:?}: {:?}\n{}", t0.elapsed(), r.status, r.output);
    assert_eq!(r.status, ExecStatus::Completed);
    assert!(r.output.contains("42"), "{}", r.output);
    assert!(
        r.output.contains("URL:https://example.invalid/plots/"),
        "{}",
        r.output
    );
    assert!(
        r.files
            .iter()
            .any(|(n, b)| n.ends_with(".svg") && !b.is_empty()),
        "{:?}",
        r.files.iter().map(|f| &f.0).collect::<Vec<_>>()
    );

    // A timeout keeps the partial output.
    let w = spawner.spawn("test", &image).await.unwrap();
    let t0 = Instant::now();
    let r = w
        .execute(req(
            "print(\"before\")$ for i:1 while true do i:i+1;",
            1_500,
        ))
        .await;
    eprintln!(
        "timeout case {:?} after {:?}: {}",
        r.status,
        t0.elapsed(),
        r.output
    );
    assert_eq!(r.status, ExecStatus::TimedOut);
    assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
    assert!(r.output.contains("before"), "{}", r.output);

    // quit() ends the process early: completed, output so far.
    let w = spawner.spawn("test", &image).await.unwrap();
    let r = w.execute(req("print(\"bye\")$ quit();", 10_000)).await;
    assert_eq!(r.status, ExecStatus::Completed);
    assert!(r.output.contains("bye"), "{}", r.output);

    // Every per-process directory is gone (the mother keeps its own).
    tokio::time::sleep(Duration::from_millis(200)).await;
    let left: Vec<_> = std::fs::read_dir(&tmp)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_dir() && !p.to_string_lossy().ends_with("-mother"))
        .collect();
    assert!(left.is_empty(), "{left:?}");

    if fork {
        // A mother that cannot start (its directory is blocked by a file):
        // workers come from the exec spawner instead.
        std::fs::write(tmp.join("blocked-mother"), "").unwrap();
        let blocked = spawner.image("blocked", manifest.clone(), true);
        for _ in 0..2 {
            let w = spawner.spawn("blocked", &blocked).await.unwrap();
            let r = w.execute(req("6*7;", 10_000)).await;
            assert_eq!(r.status, ExecStatus::Completed);
            assert!(r.output.contains("42"), "{}", r.output);
        }
        std::fs::remove_file(tmp.join("blocked-mother")).unwrap();

        // The sandbox checks through a mother, with the layers that need
        // no privileges: the child's seccomp, no_new_privs and rlimits are
        // applied by mother.lisp.
        let mut cfg = mp_config::GlobalConfig::default();
        let iso = &mut cfg.isolation;
        iso.separate_uids = false;
        iso.mount_namespace = false;
        iso.pid_namespace = false;
        iso.ipc_namespace = false;
        iso.uts_namespace = false;
        iso.net_namespace = false;
        iso.cgroups = false;
        let sandbox =
            mp_sandbox::Sandbox::new(mp_sandbox::SandboxSettings::from_config(&cfg)).unwrap();
        let launcher = mp_pool::fork::ForkLauncher {
            mother: mp_pool::fork::Mother::new(
                "check",
                &manifest,
                &tmp.join("check-mother"),
                &sandbox,
            ),
            isolation: Arc::new(sandbox.clone()),
        };
        let scratch = tmp.join("checks");
        std::fs::create_dir_all(&scratch).unwrap();
        let report = mp_sandbox::conformance::run_with(&sandbox, &launcher, &scratch).await;
        for c in &report.checks {
            eprintln!("fork check {:<24} {:?}", c.name, c.outcome);
        }
        assert!(report.failures().is_empty(), "{:?}", report.failures());
        for name in [
            "runs",
            "seccomp",
            "no_new_privs",
            "rlimits",
            "rlimit_fsize_enforced",
        ] {
            let c = report.checks.iter().find(|c| c.name == name).unwrap();
            assert_eq!(c.outcome, mp_sandbox::conformance::Outcome::Pass, "{name}");
        }
        drop(launcher);
        std::fs::remove_dir_all(&scratch).unwrap();

        // A forked worker under that sandbox: unshare, seccomp and
        // no_new_privs act per thread, so every thread of the worker must
        // carry them, including the SBCL finalizer thread started again
        // after the plan.
        let sandboxed = ExecSpawner::new(
            tmp.clone(),
            Arc::new(sandbox.clone()),
            Duration::from_secs(60),
        );
        let image2 = sandboxed.image("sandboxed", manifest.clone(), true);
        let w = sandboxed.spawn("sandboxed", &image2).await.unwrap();
        let pid = w.pid().unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let mut threads = 0;
        for t in std::fs::read_dir(format!("/proc/{pid}/task")).unwrap() {
            let status = std::fs::read_to_string(t.unwrap().path().join("status")).unwrap();
            let field = |k: &str| {
                status
                    .lines()
                    .find(|l| l.starts_with(k))
                    .map(|l| l[k.len()..].trim().to_string())
            };
            assert_eq!(field("Seccomp:").as_deref(), Some("2"), "{status}");
            assert_eq!(field("NoNewPrivs:").as_deref(), Some("1"), "{status}");
            threads += 1;
        }
        eprintln!("forked worker {pid}: {threads} thread(s), all filtered");
        let r = w.execute(req("6*7;", 10_000)).await;
        assert!(r.output.contains("42"), "{}", r.output);
        drop(image2);

        // Forked workers are children of the mother, not of this process,
        // and are reaped by it: none may be left as zombies.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let zombies = std::fs::read_dir("/proc")
            .unwrap()
            .filter_map(|e| std::fs::read_to_string(e.unwrap().path().join("stat")).ok())
            .filter(|st| st.contains("(maxima-image) Z"))
            .count();
        assert_eq!(zombies, 0, "zombie workers left");
    }

    // The pool around the real spawner, with a small floor.
    let settings = PoolSettings {
        pooled_memory_share: 0.5,
        default_floor: 3,
        ready_max_age: Duration::from_secs(3600),
        queue_wait_limit: Duration::from_secs(60),
        tick: Duration::from_millis(200),
        memory_sample_every: Duration::from_secs(1),
        default_worker_memory: manifest_memory_guess(),
        calibration: Calibration::Fixed(4),
        calibration_file: None,
    };
    let pool = Pool::new(spawner, Arc::new(SystemMemory::new()), settings);
    pool.set_ready("test", image, None);
    let t0 = Instant::now();
    let mut handles = Vec::new();
    for i in 0..8 {
        let p = pool.clone();
        handles.push(tokio::spawn(async move {
            let lease = p.acquire("test").await.unwrap();
            lease.execute(req(&format!("{i}*1000+1;"), 10_000)).await
        }));
    }
    for (i, h) in handles.into_iter().enumerate() {
        let r = h.await.unwrap();
        assert_eq!(r.status, ExecStatus::Completed);
        assert!(
            r.output.contains(&format!("{}", i * 1000 + 1)),
            "{}",
            r.output
        );
    }
    eprintln!("8 requests through the pool in {:?}", t0.elapsed());
    tokio::time::sleep(Duration::from_secs(5)).await;
    // Each Maxima process's memory, for comparing the spawners.
    for e in std::fs::read_dir("/proc").unwrap().flatten() {
        let p = e.path();
        let is_maxima = std::fs::read_to_string(p.join("stat"))
            .is_ok_and(|st| st.contains("(maxima-image) S") || st.contains("(maxima-image) R"));
        if !is_maxima {
            continue;
        }
        let Ok(rollup) = std::fs::read_to_string(p.join("smaps_rollup")) else {
            continue;
        };
        let fields: Vec<String> = rollup
            .lines()
            .filter(|l| {
                ["Rss:", "Pss:", "Private_Dirty:", "Shared_Dirty:"]
                    .iter()
                    .any(|k| l.starts_with(k))
            })
            .map(|l| l.split_whitespace().take(2).collect::<Vec<_>>().join(" "))
            .collect();
        eprintln!("{}: {}", p.display(), fields.join(", "));
    }
    let st = pool.status();
    eprintln!("{}", serde_json::to_string_pretty(&st).unwrap());
    assert!(st.endpoints[0].ready >= 3);
    pool.shutdown();
}

fn manifest_memory_guess() -> u64 {
    128 << 20
}
