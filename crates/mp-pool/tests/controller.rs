// SPDX-License-Identifier: GPL-3.0-or-later
//! The pool controller under simulated time, with a fake spawner.

use mp_pool::memory::MemoryProbe;
use mp_pool::pool::Calibration;
use mp_pool::{
    AcquireError, ExecRequest, ExecResult, ExecStatus, Pool, PoolSettings, SpawnError, Spawner,
    Worker,
};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const MIB: u64 = 1 << 20;

/// A machine with `cores` cores: a startup takes `base × slow`, stretched
/// by the number of concurrent startups beyond the core count.
struct FakeState {
    cores: f64,
    base: Duration,
    slow: Mutex<f64>,
    /// The next this many startups take three times as long.
    spikes: Mutex<u32>,
    worker_mem: u64,
    live: AtomicU64,
    starting: AtomicU32,
    spawns: AtomicU64,
    fail: AtomicBool,
    total: AtomicU64,
    external: AtomicU64,
}

#[derive(Clone)]
struct Fake(Arc<FakeState>);

impl Fake {
    fn new(cores: u32, base: Duration, worker_mem: u64, total: u64) -> Self {
        Fake(Arc::new(FakeState {
            cores: f64::from(cores),
            base,
            slow: Mutex::new(1.0),
            spikes: Mutex::new(0),
            worker_mem,
            live: AtomicU64::new(0),
            starting: AtomicU32::new(0),
            spawns: AtomicU64::new(0),
            fail: AtomicBool::new(false),
            total: AtomicU64::new(total),
            external: AtomicU64::new(0),
        }))
    }
    fn spawns(&self) -> u64 {
        self.0.spawns.load(Ordering::SeqCst)
    }
    fn set_slow(&self, f: f64) {
        *self.0.slow.lock().unwrap() = f;
    }
}

struct FakeWorker {
    image: String,
    mem: u64,
    state: Arc<FakeState>,
}

impl Drop for FakeWorker {
    fn drop(&mut self) {
        self.state.live.fetch_sub(self.mem, Ordering::SeqCst);
    }
}

impl Worker for FakeWorker {
    async fn execute(self, _req: ExecRequest) -> ExecResult {
        ExecResult {
            status: ExecStatus::Completed,
            output: self.image.clone(),
            files: Vec::new(),
        }
    }
    fn memory_bytes(&self) -> Option<u64> {
        Some(self.mem)
    }
}

impl Spawner for Fake {
    type Image = String;
    type Worker = FakeWorker;

    async fn spawn(&self, _endpoint: &str, image: &String) -> Result<FakeWorker, SpawnError> {
        let s = &self.0;
        s.spawns.fetch_add(1, Ordering::SeqCst);
        s.starting.fetch_add(1, Ordering::SeqCst);
        // A starting process holds its memory from the start.
        s.live.fetch_add(s.worker_mem, Ordering::SeqCst);
        // Let the other startups of the same batch register first.
        tokio::task::yield_now().await;
        let concurrent = f64::from(s.starting.load(Ordering::SeqCst));
        let mut factor = *s.slow.lock().unwrap() * (concurrent / s.cores).max(1.0);
        let spike = {
            let mut n = s.spikes.lock().unwrap();
            let hit = *n > 0;
            *n = n.saturating_sub(1);
            hit
        };
        if spike {
            factor *= 3.0;
        }
        tokio::time::sleep(s.base.mul_f64(factor)).await;
        s.starting.fetch_sub(1, Ordering::SeqCst);
        if s.fail.load(Ordering::SeqCst) {
            s.live.fetch_sub(s.worker_mem, Ordering::SeqCst);
            return Err(SpawnError("boom".into()));
        }
        Ok(FakeWorker {
            image: image.clone(),
            mem: s.worker_mem,
            state: s.clone(),
        })
    }

    fn image_memory(&self, image: &String) -> u64 {
        if image == "forked" { MOTHER_MEM } else { 0 }
    }
}

/// What a "forked" image holds by itself, like a fork spawner's mother.
const MOTHER_MEM: u64 = 200 * MIB;

impl MemoryProbe for Fake {
    fn available(&self) -> u64 {
        let s = &self.0;
        s.total
            .load(Ordering::SeqCst)
            .saturating_sub(s.live.load(Ordering::SeqCst))
            .saturating_sub(s.external.load(Ordering::SeqCst))
    }
}

fn settings(cal: Calibration, floor: u32, worker_mem: u64) -> PoolSettings {
    PoolSettings {
        pooled_memory_share: 0.5,
        default_floor: floor,
        ready_max_age: Duration::from_secs(3600),
        queue_wait_limit: Duration::from_secs(60),
        tick: Duration::from_millis(200),
        memory_sample_every: Duration::from_secs(1),
        default_worker_memory: worker_mem,
        calibration: cal,
        calibration_file: None,
    }
}

fn pool(fake: &Fake, s: PoolSettings) -> Pool<Fake> {
    Pool::new(fake.clone(), Arc::new(fake.clone()), s)
}

async fn wait(secs: f64) {
    tokio::time::sleep(Duration::from_secs_f64(secs)).await;
}

fn ep<'a>(st: &'a mp_pool::PoolStatus, name: &str) -> &'a mp_pool::pool::EndpointStatus {
    st.endpoints.iter().find(|e| e.name == name).unwrap()
}

/// Requests at `rate` per second for `secs`, arriving independently (as
/// concurrent HTTP requests do), each served instantly once it has a worker.
async fn drive(p: &Pool<Fake>, name: &str, rate: f64, secs: f64) {
    let n = (rate * secs) as u32;
    let start = tokio::time::Instant::now();
    let mut requests = Vec::new();
    for i in 0..n {
        tokio::time::sleep_until(start + Duration::from_secs_f64(f64::from(i) / rate)).await;
        let (p, name) = (p.clone(), name.to_string());
        requests.push(tokio::spawn(async move {
            let lease = p.acquire(&name).await.expect("served");
            let _ = lease
                .execute(ExecRequest {
                    input: "1+1;".into(),
                    timeout: Duration::from_secs(1),
                    url_base: None,
                })
                .await;
        }));
    }
    for r in requests {
        r.await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn calibration_finds_the_core_count() {
    let fake = Fake::new(6, Duration::from_secs(1), 100 * MIB, 1 << 40);
    let dir = tempfile::tempdir().unwrap();
    let mut s = settings(Calibration::Run { max: 16 }, 4, 100 * MIB);
    s.calibration_file = Some(dir.path().join("calibration.json"));
    let p = pool(&fake, s);
    p.set_ready("e", "img".into(), None);
    wait(60.0).await;
    let st = p.status();
    assert!(!st.calibrating);
    // Batches of 2, 4, 6 take 1 s; 8 takes 8/6 s, which is ≥ 15 % slower.
    assert_eq!(st.parallel_limit, 6);
    assert!(ep(&st, "e").ready >= 4);
    let saved = std::fs::read_to_string(dir.path().join("calibration.json")).unwrap();
    assert!(saved.contains("\"parallel_limit\":6"), "{saved}");
    // The extra calibration workers were trimmed back.
    assert!(ep(&st, "e").ready <= 8, "{}", ep(&st, "e").ready);
    p.shutdown();
}

#[tokio::test(start_paused = true)]
async fn queueing_failures_and_unknown_endpoints() {
    let fake = Fake::new(100, Duration::from_secs(2), 100 * MIB, 1 << 40);
    let mut s = settings(Calibration::Fixed(4), 2, 100 * MIB);
    s.queue_wait_limit = Duration::from_secs(5);
    let p = pool(&fake, s);

    assert_eq!(
        p.acquire("nope").await.err(),
        Some(AcquireError::UnknownEndpoint)
    );

    // Building: requests queue, and are served once the image is ready.
    p.set_building("e", None);
    let p2 = p.clone();
    let waiter = tokio::spawn(async move { p2.acquire("e").await.map(|_| ()) });
    wait(1.0).await;
    assert_eq!(ep(&p.status(), "e").waiting, 1);
    p.set_ready("e", "img".into(), None);
    assert!(waiter.await.unwrap().is_ok());

    // Still building after the queue wait limit: 503-style timeout.
    p.set_building("slow", None);
    assert_eq!(
        p.acquire("slow").await.err(),
        Some(AcquireError::QueueTimeout)
    );

    // A failed build fails queued and new requests at once.
    let p3 = p.clone();
    let queued = tokio::spawn(async move { p3.acquire("slow").await.map(|_| ()) });
    wait(1.0).await;
    p.set_failed("slow", "build broke");
    assert_eq!(
        queued.await.unwrap().err(),
        Some(AcquireError::Failed("build broke".into()))
    );
    assert_eq!(
        p.acquire("slow").await.err(),
        Some(AcquireError::Failed("build broke".into()))
    );
    p.shutdown();
}

#[tokio::test(start_paused = true)]
async fn target_follows_request_rate() {
    let fake = Fake::new(100, Duration::from_secs(2), 100 * MIB, 1 << 40);
    let p = pool(&fake, settings(Calibration::Fixed(16), 2, 100 * MIB));
    p.set_ready("e", "img".into(), None);
    wait(10.0).await;
    drive(&p, "e", 5.0, 40.0).await;
    let st = p.status();
    let e = ep(&st, "e");
    // λ = 5/s, T = 2 s, ×1.5 headroom: 15.
    assert!((14..=16).contains(&e.target), "target {}", e.target);
    assert!(e.ready + e.starting >= 10, "{e:?}");
    p.shutdown();
}

#[tokio::test(start_paused = true)]
async fn floors_first_when_memory_is_short() {
    // 1200 MiB in total, half of it for the pool: room for 6 workers.
    let fake = Fake::new(100, Duration::from_secs(1), 100 * MIB, 1200 * MIB);
    let p = pool(&fake, settings(Calibration::Fixed(8), 4, 100 * MIB));
    p.set_ready("a", "img".into(), None);
    p.set_ready("b", "img".into(), None);
    wait(30.0).await;
    let st = p.status();
    assert!(st.floors_unmet);
    assert_eq!((ep(&st, "a").ready, ep(&st, "b").ready), (3, 3));
    p.shutdown();
}

#[tokio::test(start_paused = true)]
async fn extra_room_goes_by_request_rate() {
    // Room for 10 workers; floors of 1; a gets 4 req/s, b 1 req/s.
    let fake = Fake::new(100, Duration::from_secs(2), 100 * MIB, 2000 * MIB);
    let p = pool(&fake, settings(Calibration::Fixed(16), 1, 100 * MIB));
    p.set_ready("a", "img".into(), None);
    p.set_ready("b", "img".into(), None);
    wait(5.0).await;
    let (pa, pb) = (p.clone(), p.clone());
    let a = tokio::spawn(async move { drive(&pa, "a", 4.0, 45.0).await });
    let b = tokio::spawn(async move { drive(&pb, "b", 1.0, 45.0).await });
    wait(35.0).await;
    let st = p.status();
    a.await.unwrap();
    b.await.unwrap();
    let (ea, eb) = (ep(&st, "a"), ep(&st, "b"));
    assert!(!st.floors_unmet);
    assert_eq!(ea.allowed + eb.allowed, 10, "{ea:?} {eb:?}");
    assert!(ea.allowed > 2 * eb.allowed, "{ea:?} {eb:?}");
    p.shutdown();
}

#[tokio::test(start_paused = true)]
async fn memory_pressure_evicts_lowest_rate_first() {
    let fake = Fake::new(100, Duration::from_secs(1), 100 * MIB, 2000 * MIB);
    let p = pool(&fake, settings(Calibration::Fixed(16), 3, 100 * MIB));
    p.set_ready("busy", "img".into(), None);
    p.set_ready("idle", "img".into(), None);
    wait(10.0).await;
    let pb = p.clone();
    let driver = tokio::spawn(async move { drive(&pb, "busy", 1.0, 20.0).await });
    wait(10.0).await;
    // Something else takes most of the memory.
    fake.0.external.store(1500 * MIB, Ordering::SeqCst);
    wait(5.0).await;
    let st = p.status();
    let (busy, idle) = (ep(&st, "busy"), ep(&st, "idle"));
    assert!(st.pooled_memory <= st.pooled_budget, "{st:?}");
    let held = |e: &mp_pool::pool::EndpointStatus| e.ready + e.starting + e.in_use;
    assert!(
        held(busy) >= 1 && idle.ready >= 1,
        "never below one: {busy:?} {idle:?}"
    );
    assert!(
        idle.ready <= held(busy),
        "the idle endpoint gives way first: {busy:?} {idle:?}"
    );
    assert!(idle.ready < 3);
    driver.await.unwrap();
    p.shutdown();
}

#[tokio::test(start_paused = true)]
async fn aimd_cuts_and_grows_the_parallel_limit() {
    let fake = Fake::new(100, Duration::from_secs(1), 10 * MIB, 1 << 40);
    let mut s = settings(Calibration::Fixed(8), 6, 10 * MIB);
    s.ready_max_age = Duration::from_secs(4); // keep startups coming
    let p = pool(&fake, s);
    p.set_ready("e", "img".into(), None);
    wait(20.0).await;
    assert_eq!(p.status().parallel_limit, 8);
    assert!(ep(&p.status(), "e").startup_baseline_seconds.is_some());

    fake.set_slow(2.0);
    let mut lowest = 8;
    for _ in 0..8 {
        wait(10.0).await;
        lowest = lowest.min(p.status().parallel_limit);
    }
    assert!(lowest < 8, "limit was never cut");
    assert!(p.status().limit_cuts >= 1);
    assert_eq!(p.status().calibrated_limit, Some(8));

    // Back to normal: the limit grows again while it is the bottleneck.
    fake.set_slow(1.0);
    wait(150.0).await;
    let grown = p.status().parallel_limit;
    assert!(grown > lowest, "limit stayed at {grown}");
    assert!(p.status().limit_raises >= 1);
    p.shutdown();
}

#[tokio::test(start_paused = true)]
async fn startup_times_are_kept_by_the_number_of_parallel_startups() {
    // Two cores: startups beyond two at once take longer.
    let fake = Fake::new(2, Duration::from_secs(1), 10 * MIB, 1 << 40);
    let mut s = settings(Calibration::Fixed(4), 4, 10 * MIB);
    s.ready_max_age = Duration::from_secs(5); // keep startups coming
    let p = pool(&fake, s);
    p.set_ready("e", "img".into(), None);
    wait(60.0).await;
    let hs = p.startup_histograms();
    let (name, hs) = &hs[0];
    assert_eq!(name, "e");
    assert_eq!(hs.len(), mp_pool::pool::STARTUP_CONCURRENCY_LABELS as usize);
    let counts: Vec<u64> = hs.iter().map(|h| h.count()).collect();
    // The first batch of four started together.
    assert!(counts[3] >= 4, "{counts:?}");
    // Every finished startup is in exactly one histogram.
    let st = p.status();
    let finished = ep(&st, "e").spawned - u64::from(ep(&st, "e").starting);
    assert_eq!(counts.iter().sum::<u64>(), finished, "{counts:?}");
    // Four at once on two cores took twice the time of one alone.
    let four = hs[3].summary();
    assert!(four["max"].as_f64().unwrap() >= 1.9, "{four}");
    p.shutdown();
}

#[tokio::test(start_paused = true)]
async fn a_single_slow_startup_does_not_cut_the_limit() {
    let fake = Fake::new(100, Duration::from_secs(1), 10 * MIB, 1 << 40);
    let mut s = settings(Calibration::Fixed(8), 6, 10 * MIB);
    s.ready_max_age = Duration::from_secs(4);
    let p = pool(&fake, s);
    p.set_ready("e", "img".into(), None);
    wait(20.0).await;
    assert_eq!(p.status().parallel_limit, 8);
    // Two outliers: enough to lift the EWMA well over +15 %, not sustained.
    *fake.0.spikes.lock().unwrap() = 2;
    for _ in 0..12 {
        wait(5.0).await;
        assert_eq!(p.status().parallel_limit, 8, "cut on an outlier");
    }
    p.shutdown();
}

#[tokio::test(start_paused = true)]
async fn ageing_and_new_images_replace_workers() {
    let fake = Fake::new(100, Duration::from_secs(1), 10 * MIB, 1 << 40);
    let mut s = settings(Calibration::Fixed(4), 2, 10 * MIB);
    s.ready_max_age = Duration::from_secs(10);
    let p = pool(&fake, s);
    p.set_ready("e", "v1".into(), None);
    wait(25.0).await;
    assert!(fake.spawns() >= 6, "spawns {}", fake.spawns());

    p.set_ready("e", "v2".into(), None);
    let lease = p.acquire("e").await.unwrap();
    let out = lease
        .execute(ExecRequest {
            input: String::new(),
            timeout: Duration::from_secs(1),
            url_base: None,
        })
        .await;
    assert_eq!(
        out.output, "v2",
        "an old-image worker served after the switch"
    );
    p.shutdown();
}

#[tokio::test(start_paused = true)]
async fn failing_spawns_back_off() {
    let fake = Fake::new(100, Duration::from_millis(100), 10 * MIB, 1 << 40);
    fake.0.fail.store(true, Ordering::SeqCst);
    let p = pool(&fake, settings(Calibration::Fixed(4), 2, 10 * MIB));
    p.set_ready("e", "img".into(), None);
    wait(30.0).await;
    let st = p.status();
    assert_eq!(ep(&st, "e").last_spawn_error.as_deref(), Some("boom"));
    // Exponential back-off: a handful of attempts, not hundreds.
    assert!(fake.spawns() < 30, "spawns {}", fake.spawns());
    fake.0.fail.store(false, Ordering::SeqCst);
    wait(40.0).await;
    assert!(ep(&p.status(), "e").ready >= 2);
    p.shutdown();
}

#[tokio::test(start_paused = true)]
async fn calibration_waits_for_image_builds() {
    let fake = Fake::new(6, Duration::from_secs(1), 100 * MIB, 1 << 40);
    let p = pool(&fake, settings(Calibration::Run { max: 16 }, 3, 100 * MIB));
    p.set_ready("a", "img".into(), None);
    p.set_building("b", None);
    wait(30.0).await;
    let st = p.status();
    assert!(!st.calibrating);
    assert_eq!(st.parallel_limit, 2, "not calibrated while b builds");
    assert_eq!(ep(&st, "a").ready, 3, "pools fill meanwhile");
    p.set_ready("b", "img".into(), None);
    wait(60.0).await;
    assert_eq!(p.status().parallel_limit, 6);
    p.shutdown();
}

#[tokio::test(start_paused = true)]
async fn an_images_own_memory_counts_against_the_budget() {
    // 1200 MiB in total, half of it for the pool: room for 6 workers, but
    // the image's mother takes 200 MiB of that half, leaving room for 4.
    let fake = Fake::new(100, Duration::from_secs(1), 100 * MIB, 1200 * MIB);
    fake.0.external.store(MOTHER_MEM, Ordering::SeqCst);
    let p = pool(&fake, settings(Calibration::Fixed(8), 8, 100 * MIB));
    p.set_ready("a", "forked".into(), None);
    wait(30.0).await;
    let st = p.status();
    let a = ep(&st, "a");
    assert_eq!(a.image_memory, MOTHER_MEM);
    assert_eq!(a.ready, 4, "{a:?}");
    assert!(st.floors_unmet);
    assert_eq!(st.pooled_memory, 4 * 100 * MIB + MOTHER_MEM);
    p.shutdown();
}
