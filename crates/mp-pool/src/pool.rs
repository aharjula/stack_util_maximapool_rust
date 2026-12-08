// SPDX-License-Identifier: GPL-3.0-or-later
//! The pool controller: how many workers each endpoint keeps ready, and when
//! to start them.
//!
//! There is no pool size to configure. The controller sizes each endpoint's
//! pool from its request rate and its workers' startup time, and the pools
//! together from the memory available.
//!
//! # State
//!
//! Each endpoint has a phase (building, ready with an image, or failed), a
//! queue of ready workers, a queue of waiting requests, and statistics: the
//! request rate over the last 30 seconds, an average of its workers' startup
//! times and memory, and how many workers are starting or in use. A
//! controller task wakes on every event (a request, a finished startup, a
//! returned worker) and at least every 200 ms, and runs one tick.
//!
//! # One tick
//!
//! 1. **Memory.** About once a second it samples the memory available to the
//!    server (the smaller of what its cgroup allows and the system's
//!    `MemAvailable`), the actual footprint (PSS) of every ready worker, and
//!    what each image holds apart from its workers (the fork spawner's
//!    mother).
//! 2. **Age.** Ready workers older than `ready_max_age` (default one hour)
//!    are retired, so that no process waits indefinitely.
//! 3. **Targets.** Each endpoint's target is
//!    `max(floor, ceil(rate × startup time × 1.5), waiting requests)`: enough
//!    workers to cover the requests that arrive while replacements start,
//!    with headroom. The floor (default 10, at least 1) is what an idle
//!    endpoint keeps.
//! 4. **Budget.** Ready and starting workers, plus the images' own memory, may
//!    use `pooled_memory_share` (default half) of the memory the pool could
//!    use: what is available plus what its own workers hold. The rest is for
//!    workers that are evaluating. Floors are allotted first, round-robin,
//!    busiest endpoint first; the remaining room goes one worker at a time to
//!    the endpoint with the highest `rate / (extra workers + 1)` below its
//!    target. If not even the floors fit, that is reported, and every ready
//!    endpoint is still allowed one worker.
//! 5. **Pressure.** If the pooled memory exceeds the budget, ready workers are
//!    evicted, from the endpoint with the lowest request rate first, never
//!    below one per endpoint.
//! 6. **Parallel startups.** How many workers may start at once is limited.
//!    Once, on the first ready image, the limit is calibrated: batches of 2,
//!    4, 6, ... workers are started (three times each), and the first batch
//!    size whose median startup is at least 15 % (and 5 ms) slower than the
//!    previous one ends the search. The result is saved in the state
//!    directory and reused at the next start. Afterwards the limit adapts:
//!    when startups stay more than 15 % slower than the endpoint's baseline
//!    it is cut by about a quarter; when they stay near the baseline and the
//!    limit was actually holding startups back, it grows by one.
//! 7. **Starting.** Endpoints below their allowance get new workers,
//!    endpoints with waiting requests first, then by the largest shortfall,
//!    within the parallel limit and the remaining budget. A failed start backs
//!    off exponentially (2 to 30 seconds) and is shown on the status page.
//!
//! # Requests
//!
//! [`Pool::acquire`] takes the oldest ready worker of the endpoint, or queues
//! the request until the controller hands one over or the queue wait limit
//! runs out. It fails at once for an endpoint whose build failed. The
//! [`WorkerLease`] it returns counts the worker as in use until it is
//! dropped.
//!
//! # Images and generations
//!
//! [`Pool::set_building`], [`Pool::set_ready`] and [`Pool::set_failed`] start
//! a new generation for an endpoint: its ready workers are killed, and
//! workers still starting from an older image are discarded when they become
//! ready, so an old image never serves after a reload.
//!
//! Time comes from `tokio::time`, so the tests drive the controller with a
//! paused clock and a fake spawner whose startups slow down when too many run
//! at once.

use crate::histogram::{Histogram, Unit};
use crate::memory::MemoryProbe;
use crate::spawner::{ExecRequest, ExecResult, Spawner, Worker};
use serde::Serialize;
use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, oneshot};
use tokio::time::Instant;

const RATE_WINDOW: Duration = Duration::from_secs(30);
const HEADROOM: f64 = 1.5;
const EWMA_ALPHA: f64 = 0.3;
const BASELINE_SAMPLES: usize = 5;
const SLOWDOWN: f64 = 1.15;
/// Differences below this are scheduler jitter, not a slowdown; it matters
/// for images that start in a few tens of milliseconds.
const JITTER_SECS: f64 = 0.005;
/// Each calibration batch size is measured this many times.
const CALIBRATION_ROUNDS: u32 = 3;
const NEAR_BASELINE: f64 = 1.05;
/// A cut needs this many slow startups in a row on one endpoint, not just a
/// high average: one outlier keeps the EWMA up for several samples.
const SUSTAINED_SLOW: u32 = 3;
const AIMD_COOLDOWN: Duration = Duration::from_secs(10);
const AIMD_GROWTH_AFTER: Duration = Duration::from_secs(60);
const RECENT: Duration = Duration::from_secs(60);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// Startup histograms are kept per number of startups running at once, from
/// 1 to this; the last also holds everything above.
pub const STARTUP_CONCURRENCY_LABELS: u32 = 8;

/// How the limit on parallel worker startups is found.
#[derive(Debug, Clone)]
pub enum Calibration {
    /// Measure at the first ready image, stepping N by 2 up to `max`.
    Run {
        /// The largest batch size to try.
        max: u32,
    },
    /// Start from this limit (e.g. saved from an earlier calibration).
    Fixed(u32),
}

/// The pool's settings; a reload can change them at run time
/// ([`Pool::update_settings`]).
#[derive(Debug, Clone)]
pub struct PoolSettings {
    /// Share of the memory the pool could use that ready and starting
    /// workers (and images' own memory) may take; the rest is for workers
    /// that are evaluating.
    pub pooled_memory_share: f64,
    /// Ready workers an endpoint keeps when idle, unless its own floor is set.
    pub default_floor: u32,
    /// Ready workers older than this are replaced.
    pub ready_max_age: Duration,
    /// How long a request may wait for a worker before it gets `503`.
    pub queue_wait_limit: Duration,
    /// The controller runs at least this often, besides on every event.
    pub tick: Duration,
    /// How often memory is sampled.
    pub memory_sample_every: Duration,
    /// Footprint assumed for an endpoint's workers until one is measured.
    pub default_worker_memory: u64,
    /// Calibrate the parallel startup limit, or use a fixed one.
    pub calibration: Calibration,
    /// Where the calibrated limit is saved for the next start.
    pub calibration_file: Option<PathBuf>,
}

impl PoolSettings {
    /// Settings from the global configuration. A limit saved by an earlier
    /// calibration in `<state_dir>/calibration.json` is used as the start.
    pub fn from_config(cfg: &mp_config::GlobalConfig) -> Self {
        let file = cfg.state_dir.join("calibration.json");
        let saved = std::fs::read(&file)
            .ok()
            .and_then(|b| serde_json::from_slice::<SavedCalibration>(&b).ok())
            .map(|s| s.parallel_limit)
            .filter(|l| *l >= 1);
        PoolSettings {
            pooled_memory_share: cfg.pool.pooled_memory_share,
            default_floor: cfg.pool.default_floor,
            ready_max_age: cfg.limits.ready_max_age,
            queue_wait_limit: cfg.limits.queue_wait_limit,
            tick: Duration::from_millis(200),
            memory_sample_every: Duration::from_secs(1),
            default_worker_memory: 256 << 20,
            calibration: match saved {
                Some(l) => Calibration::Fixed(l),
                None => Calibration::Run { max: 32 },
            },
            calibration_file: Some(file),
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SavedCalibration {
    parallel_limit: u32,
}

/// Why [`Pool::acquire`] gave no worker.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, Serialize)]
pub enum AcquireError {
    /// The endpoint does not exist (or was removed while the request waited).
    #[error("no such endpoint")]
    UnknownEndpoint,
    /// The endpoint's image failed to build; the message says why.
    #[error("the endpoint is not available: {0}")]
    Failed(String),
    /// No worker became available within the queue wait limit.
    #[error("no Maxima process became available in time")]
    QueueTimeout,
}

/// Snapshot for status pages and metrics.
#[derive(Debug, Clone, Serialize)]
pub struct PoolStatus {
    /// How many workers may start at the same time.
    pub parallel_limit: u32,
    /// What calibration found (or the saved result it started from); the
    /// limit then adapts from it.
    pub calibrated_limit: Option<u32>,
    /// How often the adaptation cut the limit, and how often it raised it.
    pub limit_cuts: u64,
    pub limit_raises: u64,
    /// Whether that limit is being calibrated now.
    pub calibrating: bool,
    /// Workers starting now, over all endpoints.
    pub starting: u32,
    /// Memory available to the server, as last sampled (bytes).
    pub available_memory: u64,
    /// Memory held by ready and starting workers and by images (bytes).
    pub pooled_memory: u64,
    /// The most that pooled memory may be (bytes).
    pub pooled_budget: u64,
    /// Whether the endpoints' floors do not all fit into the budget.
    pub floors_unmet: bool,
    /// Each endpoint's state.
    pub endpoints: Vec<EndpointStatus>,
}

/// One endpoint's part of [`PoolStatus`].
#[derive(Debug, Clone, Serialize)]
pub struct EndpointStatus {
    /// The endpoint's name.
    pub name: String,
    /// "building", "ready" or "failed".
    pub state: &'static str,
    /// Why the endpoint is failed, if it is.
    pub error: Option<String>,
    /// Workers waiting for a request.
    pub ready: u32,
    /// Workers starting.
    pub starting: u32,
    /// Workers evaluating a request.
    pub in_use: u32,
    /// Requests waiting for a worker.
    pub waiting: u32,
    /// Ready workers kept even when idle.
    pub floor: u32,
    /// Ready workers the request rate calls for (at least the floor).
    pub target: u32,
    /// Ready workers the memory budget allows it.
    pub allowed: u32,
    /// Requests per second over the last 30 seconds.
    pub requests_per_second: f64,
    /// Average time for a worker to become ready.
    pub startup_seconds: Option<f64>,
    /// The startup time slowdowns are measured against.
    pub startup_baseline_seconds: Option<f64>,
    /// Average memory (PSS) of a ready worker, or the default estimate.
    pub worker_memory: Option<u64>,
    /// Memory the endpoint's image holds apart from its workers (the fork
    /// spawner's mother), as last measured.
    pub image_memory: u64,
    /// Workers started since the endpoint was registered.
    pub spawned: u64,
    /// Requests served.
    pub served: u64,
    /// Why the last failed worker start failed.
    pub last_spawn_error: Option<String>,
}

enum Phase<I> {
    Building,
    Ready(Arc<I>),
    Failed(String),
}

struct ReadyWorker<W> {
    worker: W,
    since: Instant,
    memory: Option<u64>,
}

type Waiter<W> = oneshot::Sender<Result<W, AcquireError>>;

struct Ep<S: Spawner> {
    floor: u32,
    generation: u64,
    phase: Phase<S::Image>,
    ready: VecDeque<ReadyWorker<S::Worker>>,
    starting: u32,
    in_use: u32,
    waiters: VecDeque<Waiter<S::Worker>>,
    arrivals: VecDeque<Instant>,
    rate: f64,
    startup_ewma: Option<f64>,
    baseline: Option<f64>,
    first_samples: Vec<f64>,
    /// Consecutive startups slower than the baseline allows.
    slow_streak: u32,
    /// Startup times by how many startups ran at once (index 0: alone),
    /// kept across generations: they are cumulative metrics.
    startups: Arc<Vec<Histogram>>,
    last_startup_at: Option<Instant>,
    memory_ewma: Option<f64>,
    /// The image's own memory (see [`Spawner::image_memory`]), as last sampled.
    image_memory: u64,
    failures: u32,
    retry_at: Option<Instant>,
    last_error: Option<String>,
    target: u32,
    allowed: u32,
    spawned: u64,
    served: u64,
}

impl<S: Spawner> Ep<S> {
    fn new(floor: u32) -> Self {
        Ep {
            floor,
            generation: 0,
            phase: Phase::Building,
            ready: VecDeque::new(),
            starting: 0,
            in_use: 0,
            waiters: VecDeque::new(),
            arrivals: VecDeque::new(),
            rate: 0.0,
            startup_ewma: None,
            baseline: None,
            first_samples: Vec::new(),
            slow_streak: 0,
            startups: Arc::new(
                (0..STARTUP_CONCURRENCY_LABELS)
                    .map(|_| Histogram::new(Unit::StartupSeconds))
                    .collect(),
            ),
            last_startup_at: None,
            memory_ewma: None,
            image_memory: 0,
            failures: 0,
            retry_at: None,
            last_error: None,
            target: floor,
            allowed: 0,
            spawned: 0,
            served: 0,
        }
    }

    /// New image or state: old workers must never serve again.
    fn new_generation(&mut self, victims: &mut Vec<S::Worker>) {
        self.generation += 1;
        victims.extend(self.ready.drain(..).map(|r| r.worker));
        self.startup_ewma = None;
        self.baseline = None;
        self.first_samples.clear();
        self.slow_streak = 0;
        self.failures = 0;
        self.retry_at = None;
        self.last_error = None;
    }

    fn worker_memory(&self, default: u64) -> u64 {
        self.memory_ewma.map(|m| m as u64).unwrap_or(default)
    }

    fn record_startup(&mut self, secs: f64, now: Instant) {
        self.startup_ewma = Some(match self.startup_ewma {
            Some(e) => e + EWMA_ALPHA * (secs - e),
            None => secs,
        });
        self.last_startup_at = Some(now);
        match self.baseline {
            Some(b) if is_slow(secs, b) => self.slow_streak += 1,
            _ => self.slow_streak = 0,
        }
        if self.baseline.is_none() {
            self.first_samples.push(secs);
            if self.first_samples.len() >= BASELINE_SAMPLES {
                self.baseline = Some(median(&mut self.first_samples.clone()));
            }
        }
    }

    /// Hands a worker to the first waiter still waiting, or keeps it.
    fn deliver(&mut self, mut worker: S::Worker, memory: Option<u64>, now: Instant) {
        while let Some(tx) = self.waiters.pop_front() {
            match tx.send(Ok(worker)) {
                Ok(()) => {
                    self.in_use += 1;
                    self.served += 1;
                    return;
                }
                Err(Ok(w)) => worker = w,
                Err(Err(_)) => unreachable!("we sent Ok"),
            }
        }
        self.ready.push_back(ReadyWorker {
            worker,
            since: now,
            memory,
        });
    }
}

enum Calib {
    Pending {
        max: u32,
    },
    Running {
        endpoint: String,
        generation: u64,
        n: u32,
        max: u32,
        outstanding: u32,
        /// Rounds of the current batch size started so far.
        round: u32,
        results: Vec<f64>,
        previous: Option<(u32, f64)>,
    },
    Done,
}

struct State<S: Spawner> {
    eps: BTreeMap<String, Ep<S>>,
    limit: u32,
    calibrated: Option<u32>,
    limit_cuts: u64,
    limit_raises: u64,
    starting_total: u32,
    calib: Calib,
    last_change: Option<Instant>,
    good_since: Option<Instant>,
    saturated_at: Option<Instant>,
    available: u64,
    /// What the pool could use, fixed at each memory sample: available memory
    /// plus what its own workers hold (ready ones as measured, starting and
    /// in-use ones as estimated). A starting worker's memory is partly still
    /// in `available`, so this overstates a little while workers start.
    capacity: u64,
    last_memory_sample: Option<Instant>,
    budget: u64,
    pooled: u64,
    floors_unmet: bool,
    shutdown: bool,
}

struct Shared<S: Spawner> {
    spawner: S,
    memory: Arc<dyn MemoryProbe>,
    /// Changeable at run time (reload); the calibration fields only matter
    /// at start.
    settings: Mutex<PoolSettings>,
    state: Mutex<State<S>>,
    wake: Notify,
}

impl<S: Spawner> Shared<S> {
    fn settings(&self) -> PoolSettings {
        self.settings.lock().expect("settings lock").clone()
    }
}

/// The pool. Cheap to clone; the controller task stops on [`Pool::shutdown`].
pub struct Pool<S: Spawner> {
    shared: Arc<Shared<S>>,
}

impl<S: Spawner> Clone for Pool<S> {
    fn clone(&self) -> Self {
        Pool {
            shared: self.shared.clone(),
        }
    }
}

/// A worker taken from the pool for one request.
pub struct WorkerLease<S: Spawner> {
    worker: Option<S::Worker>,
    shared: Arc<Shared<S>>,
    endpoint: String,
}

impl<S: Spawner> WorkerLease<S> {
    /// Evaluates `req` with the leased worker, which is destroyed afterwards.
    pub async fn execute(mut self, req: ExecRequest) -> ExecResult {
        let worker = self.worker.take().expect("unused lease");
        worker.execute(req).await
    }
}

impl<S: Spawner> Drop for WorkerLease<S> {
    fn drop(&mut self) {
        if let Some(w) = self.worker.take() {
            drop_workers(vec![w]);
        }
        let mut st = self.shared.state.lock().expect("pool lock");
        if let Some(ep) = st.eps.get_mut(&self.endpoint) {
            ep.in_use = ep.in_use.saturating_sub(1);
        }
        drop(st);
        self.shared.wake.notify_one();
    }
}

/// Killing a worker may block briefly (cgroup removal), so it happens off
/// the async threads.
fn drop_workers<W: Send + 'static>(victims: Vec<W>) {
    if victims.is_empty() {
        return;
    }
    if tokio::runtime::Handle::try_current().is_ok() {
        tokio::task::spawn_blocking(move || drop(victims));
    } else {
        drop(victims);
    }
}

impl<S: Spawner> Pool<S> {
    /// The spawner the pool starts workers with.
    pub fn spawner(&self) -> &S {
        &self.shared.spawner
    }

    /// A pool starting workers with `spawner` and sampling memory through
    /// `memory`. Starts the controller task, so it must be called inside a
    /// tokio runtime. Endpoints are added with [`Pool::set_building`] or
    /// [`Pool::set_ready`].
    pub fn new(spawner: S, memory: Arc<dyn MemoryProbe>, settings: PoolSettings) -> Self {
        let (limit, calib) = match settings.calibration {
            Calibration::Fixed(l) => (l.max(1), Calib::Done),
            Calibration::Run { max } => (2, Calib::Pending { max: max.max(2) }),
        };
        let calibrated = matches!(calib, Calib::Done).then_some(limit);
        let shared = Arc::new(Shared {
            spawner,
            memory,
            settings: Mutex::new(settings),
            state: Mutex::new(State {
                eps: BTreeMap::new(),
                limit,
                calibrated,
                limit_cuts: 0,
                limit_raises: 0,
                starting_total: 0,
                calib,
                last_change: None,
                good_since: None,
                saturated_at: None,
                available: 0,
                capacity: 0,
                last_memory_sample: None,
                budget: 0,
                pooled: 0,
                floors_unmet: false,
                shutdown: false,
            }),
            wake: Notify::new(),
        });
        let s = shared.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = s.wake.notified() => {}
                    _ = tokio::time::sleep(s.settings().tick) => {}
                }
                if !tick(&s) {
                    break;
                }
            }
        });
        Pool { shared }
    }

    fn floor_or_default(&self, floor: Option<u32>) -> u32 {
        floor.unwrap_or(self.shared.settings().default_floor).max(1)
    }

    fn with_endpoint(
        &self,
        name: &str,
        floor: Option<u32>,
        f: impl FnOnce(&mut Ep<S>, &mut Vec<S::Worker>),
    ) {
        let floor = self.floor_or_default(floor);
        let mut victims = Vec::new();
        {
            let mut st = self.shared.state.lock().expect("pool lock");
            let ep = st
                .eps
                .entry(name.to_string())
                .or_insert_with(|| Ep::new(floor));
            ep.floor = floor;
            f(ep, &mut victims);
        }
        drop_workers(victims);
        self.shared.wake.notify_one();
    }

    /// Changes settings at run time (a reload). Floors of endpoints that use
    /// the default are updated with [`Pool::set_floor`].
    pub fn update_settings(&self, f: impl FnOnce(&mut PoolSettings)) {
        f(&mut self.shared.settings.lock().expect("settings lock"));
        self.shared.wake.notify_one();
    }

    /// Changes an endpoint's floor without touching its workers.
    pub fn set_floor(&self, name: &str, floor: Option<u32>) {
        let floor = self.floor_or_default(floor);
        if let Some(ep) = self
            .shared
            .state
            .lock()
            .expect("pool lock")
            .eps
            .get_mut(name)
        {
            ep.floor = floor;
        }
        self.shared.wake.notify_one();
    }

    /// The endpoint's image is being (re)built: requests queue meanwhile and
    /// no old worker serves again.
    pub fn set_building(&self, name: &str, floor: Option<u32>) {
        self.with_endpoint(name, floor, |ep, victims| {
            ep.new_generation(victims);
            ep.phase = Phase::Building;
        });
    }

    /// A new image is ready; queued requests are served from it.
    pub fn set_ready(&self, name: &str, image: S::Image, floor: Option<u32>) {
        self.with_endpoint(name, floor, |ep, victims| {
            ep.new_generation(victims);
            ep.phase = Phase::Ready(Arc::new(image));
        });
    }

    /// The endpoint cannot serve: queued and future requests fail at once.
    pub fn set_failed(&self, name: &str, message: &str) {
        self.with_endpoint(name, None, |ep, victims| {
            ep.new_generation(victims);
            ep.phase = Phase::Failed(message.to_string());
            for w in ep.waiters.drain(..) {
                let _ = w.send(Err(AcquireError::Failed(message.to_string())));
            }
        });
    }

    /// Forgets an endpoint: its ready workers are killed, its waiting
    /// requests fail, and workers still starting for it are discarded.
    pub fn remove(&self, name: &str) {
        let mut victims = Vec::new();
        {
            let mut st = self.shared.state.lock().expect("pool lock");
            if let Some(mut ep) = st.eps.remove(name) {
                victims.extend(ep.ready.drain(..).map(|r| r.worker));
                for w in ep.waiters.drain(..) {
                    let _ = w.send(Err(AcquireError::UnknownEndpoint));
                }
            }
        }
        drop_workers(victims);
        self.shared.wake.notify_one();
    }

    /// Takes a ready worker, waiting up to the queue wait limit.
    pub async fn acquire(&self, name: &str) -> Result<WorkerLease<S>, AcquireError> {
        let lease = |w| WorkerLease {
            worker: Some(w),
            shared: self.shared.clone(),
            endpoint: name.to_string(),
        };
        let mut rx = {
            let mut st = self.shared.state.lock().expect("pool lock");
            let ep = st.eps.get_mut(name).ok_or(AcquireError::UnknownEndpoint)?;
            ep.arrivals.push_back(Instant::now());
            if let Phase::Failed(m) = &ep.phase {
                return Err(AcquireError::Failed(m.clone()));
            }
            if let Some(r) = ep.ready.pop_front() {
                ep.in_use += 1;
                ep.served += 1;
                drop(st);
                self.shared.wake.notify_one();
                return Ok(lease(r.worker));
            }
            let (tx, rx) = oneshot::channel();
            ep.waiters.push_back(tx);
            rx
        };
        self.shared.wake.notify_one();
        let queue_wait_limit = self.shared.settings().queue_wait_limit;
        match tokio::time::timeout(queue_wait_limit, &mut rx).await {
            Ok(Ok(Ok(w))) => Ok(lease(w)),
            Ok(Ok(Err(e))) => Err(e),
            Ok(Err(_)) => Err(AcquireError::UnknownEndpoint),
            Err(_) => {
                // A worker may have been handed over just now.
                rx.close();
                match rx.try_recv() {
                    Ok(Ok(w)) => Ok(lease(w)),
                    Ok(Err(e)) => Err(e),
                    Err(_) => Err(AcquireError::QueueTimeout),
                }
            }
        }
    }

    /// Each endpoint's startup time histograms: index `i` holds the startups
    /// that began with `i + 1` startups running at once (counting
    /// themselves), the last one everything from
    /// [`STARTUP_CONCURRENCY_LABELS`] up. Calibration startups are left out.
    pub fn startup_histograms(&self) -> Vec<(String, Arc<Vec<Histogram>>)> {
        let st = self.shared.state.lock().expect("pool lock");
        st.eps
            .iter()
            .map(|(n, e)| (n.clone(), e.startups.clone()))
            .collect()
    }

    /// A snapshot of the pool for the status pages and metrics.
    pub fn status(&self) -> PoolStatus {
        let st = self.shared.state.lock().expect("pool lock");
        let default_mem = self.shared.settings().default_worker_memory;
        PoolStatus {
            parallel_limit: st.limit,
            calibrated_limit: st.calibrated,
            limit_cuts: st.limit_cuts,
            limit_raises: st.limit_raises,
            calibrating: matches!(st.calib, Calib::Running { .. }),
            starting: st.starting_total,
            available_memory: st.available,
            pooled_memory: st.pooled,
            pooled_budget: st.budget,
            floors_unmet: st.floors_unmet,
            endpoints: st
                .eps
                .iter()
                .map(|(name, ep)| EndpointStatus {
                    name: name.clone(),
                    state: match ep.phase {
                        Phase::Building => "building",
                        Phase::Ready(_) => "ready",
                        Phase::Failed(_) => "failed",
                    },
                    error: match &ep.phase {
                        Phase::Failed(m) => Some(m.clone()),
                        _ => None,
                    },
                    ready: ep.ready.len() as u32,
                    starting: ep.starting,
                    in_use: ep.in_use,
                    waiting: ep.waiters.iter().filter(|w| !w.is_closed()).count() as u32,
                    floor: ep.floor,
                    target: ep.target,
                    allowed: ep.allowed,
                    requests_per_second: ep.rate,
                    startup_seconds: ep.startup_ewma,
                    startup_baseline_seconds: ep.baseline,
                    worker_memory: Some(ep.worker_memory(default_mem)),
                    image_memory: ep.image_memory,
                    spawned: ep.spawned,
                    served: ep.served,
                    last_spawn_error: ep.last_error.clone(),
                })
                .collect(),
        }
    }

    /// Stops the controller and kills all ready workers.
    pub fn shutdown(&self) {
        let mut victims = Vec::new();
        {
            let mut st = self.shared.state.lock().expect("pool lock");
            st.shutdown = true;
            for ep in st.eps.values_mut() {
                victims.extend(ep.ready.drain(..).map(|r| r.worker));
                ep.waiters.clear();
            }
        }
        drop_workers(victims);
        self.shared.wake.notify_one();
    }
}

fn median(v: &mut [f64]) -> f64 {
    v.sort_by(|a, b| a.total_cmp(b));
    let n = v.len();
    if n % 2 == 1 {
        v[n / 2]
    } else {
        (v[n / 2 - 1] + v[n / 2]) / 2.0
    }
}

/// One controller pass. Returns false once shut down.
fn tick<S: Spawner>(shared: &Arc<Shared<S>>) -> bool {
    let now = Instant::now();
    let settings = shared.settings();
    let set = &settings;
    let mut victims = Vec::new();
    let mut launches: Vec<(String, Arc<S::Image>, u64, bool)> = Vec::new();
    {
        let mut guard = shared.state.lock().expect("pool lock");
        let st = &mut *guard;
        if st.shutdown {
            return false;
        }

        // 1. Memory.
        if st
            .last_memory_sample
            .is_none_or(|t| now - t >= set.memory_sample_every)
        {
            st.available = shared.memory.available();
            st.last_memory_sample = Some(now);
            for ep in st.eps.values_mut() {
                ep.image_memory = match &ep.phase {
                    Phase::Ready(image) => shared.spawner.image_memory(image),
                    _ => 0,
                };
                for r in ep.ready.iter_mut() {
                    if let Some(m) = r.worker.memory_bytes() {
                        r.memory = Some(m);
                        ep.memory_ewma = Some(match ep.memory_ewma {
                            Some(e) => e + EWMA_ALPHA * (m as f64 - e),
                            None => m as f64,
                        });
                    }
                }
            }
        }

        // 2. Age.
        for ep in st.eps.values_mut() {
            while ep
                .ready
                .front()
                .is_some_and(|r| now - r.since >= set.ready_max_age)
            {
                victims.push(ep.ready.pop_front().expect("checked").worker);
            }
        }

        // 3. Rates and targets.
        for ep in st.eps.values_mut() {
            while ep.arrivals.front().is_some_and(|t| now - *t > RATE_WINDOW) {
                ep.arrivals.pop_front();
            }
            ep.rate = ep.arrivals.len() as f64 / RATE_WINDOW.as_secs_f64();
            let t_startup = ep.startup_ewma.unwrap_or(1.0);
            let by_rate = (ep.rate * t_startup * HEADROOM).ceil() as u32;
            // Queued requests need workers whatever the rate estimate says.
            let queued = ep.waiters.iter().filter(|w| !w.is_closed()).count() as u32;
            ep.target = ep.floor.max(by_rate).max(queued);
        }

        // 4. Budget and allocation.
        let default_mem = set.default_worker_memory;
        let mut ready_mem = 0u64;
        let mut starting_mem = 0u64;
        let mut in_use = 0u64;
        let mut image_mem = 0u64;
        for ep in st.eps.values() {
            image_mem += ep.image_memory;
            let est = ep.worker_memory(default_mem);
            ready_mem += ep
                .ready
                .iter()
                .map(|r| r.memory.unwrap_or(est))
                .sum::<u64>();
            starting_mem += u64::from(ep.starting) * est;
            in_use += u64::from(ep.in_use) * est;
        }
        if st.last_memory_sample == Some(now) {
            st.capacity = st
                .available
                .saturating_add(ready_mem)
                .saturating_add(starting_mem)
                .saturating_add(in_use)
                .saturating_add(image_mem);
        }
        st.budget = (st.capacity as f64 * set.pooled_memory_share) as u64;
        // An image's own memory (a mother process) is pooled memory too:
        // it exists only to keep workers ready.
        st.pooled = ready_mem + starting_mem + image_mem;
        allocate(st, default_mem);

        // 5. Pressure.
        if st.pooled > st.budget {
            let mut order: Vec<String> = st.eps.keys().cloned().collect();
            order.sort_by(|a, b| st.eps[a].rate.total_cmp(&st.eps[b].rate));
            for pass_floor_at_one in [false, true] {
                for name in &order {
                    let ep = st.eps.get_mut(name).expect("listed");
                    let keep = if pass_floor_at_one {
                        1
                    } else {
                        ep.allowed.max(1)
                    } as usize;
                    while st.pooled > st.budget && ep.ready.len() > keep {
                        let r = ep.ready.pop_front().expect("non-empty");
                        st.pooled = st
                            .pooled
                            .saturating_sub(r.memory.unwrap_or(ep.worker_memory(default_mem)));
                        victims.push(r.worker);
                    }
                }
            }
        }
        // Far above the allowance (e.g. after calibration): trim.
        for ep in st.eps.values_mut() {
            let allowed = ep.allowed.max(1) as usize;
            if ep.ready.len() > 2 * allowed {
                while ep.ready.len() > allowed {
                    victims.push(ep.ready.pop_front().expect("non-empty").worker);
                }
            }
        }

        // 6. Calibration and AIMD.
        calibrate(st, set, now, default_mem, &mut launches);
        if matches!(st.calib, Calib::Done) {
            aimd(st, now);
        }

        // 7. Normal spawning; paused only while calibration batches run.
        if !matches!(st.calib, Calib::Running { .. }) {
            let mut order: Vec<String> = st.eps.keys().cloned().collect();
            order.sort_by_key(|n| {
                let ep = &st.eps[n];
                let have = ep.ready.len() as u32 + ep.starting;
                (
                    std::cmp::Reverse(ep.waiters.len()),
                    std::cmp::Reverse(ep.allowed.saturating_sub(have)),
                )
            });
            let mut remaining = st.budget.saturating_sub(st.pooled);
            for name in order {
                let ep = st.eps.get_mut(&name).expect("listed");
                let Phase::Ready(image) = &ep.phase else {
                    continue;
                };
                if ep.retry_at.is_some_and(|t| now < t) {
                    continue;
                }
                let est = ep.worker_memory(default_mem);
                loop {
                    let have = ep.ready.len() as u32 + ep.starting;
                    if have >= ep.allowed {
                        break;
                    }
                    if st.starting_total >= st.limit {
                        st.saturated_at = Some(now);
                        break;
                    }
                    // The first worker of an endpoint starts regardless of
                    // memory: no endpoint is left without one.
                    if have > 0 && remaining < est {
                        break;
                    }
                    remaining = remaining.saturating_sub(est);
                    ep.starting += 1;
                    ep.spawned += 1;
                    st.starting_total += 1;
                    launches.push((name.clone(), image.clone(), ep.generation, false));
                }
            }
        }
    }
    drop_workers(victims);
    // Everything launched in this tick starts together.
    let concurrent = shared.state.lock().expect("pool lock").starting_total;
    for (name, image, generation, calibrating) in launches {
        launch(
            shared.clone(),
            name,
            image,
            generation,
            calibrating,
            concurrent,
        );
    }
    true
}

/// Shares the budget: floors first (round-robin by rate), then the rest
/// towards the targets in proportion to the rates.
fn allocate<S: Spawner>(st: &mut State<S>, default_mem: u64) {
    let mut names: Vec<String> = st
        .eps
        .iter()
        .filter(|(_, e)| matches!(e.phase, Phase::Ready(_)))
        .map(|(n, _)| n.clone())
        .collect();
    names.sort_by(|a, b| st.eps[b].rate.total_cmp(&st.eps[a].rate).then(a.cmp(b)));
    for ep in st.eps.values_mut() {
        ep.allowed = 0;
    }
    let mut budget = st.budget;
    let cost = |ep: &Ep<S>| ep.worker_memory(default_mem);

    let max_floor = names.iter().map(|n| st.eps[n].floor).max().unwrap_or(0);
    let mut unmet = false;
    'floors: for round in 1..=max_floor {
        for n in &names {
            let ep = st.eps.get_mut(n).expect("listed");
            if round > ep.floor {
                continue;
            }
            let c = cost(ep);
            if budget < c {
                unmet = true;
                break 'floors;
            }
            budget -= c;
            ep.allowed += 1;
        }
    }
    st.floors_unmet = unmet;
    if unmet {
        // Every endpoint keeps one worker, whatever the memory says.
        for n in &names {
            let ep = st.eps.get_mut(n).expect("listed");
            ep.allowed = ep.allowed.max(1);
        }
        return;
    }
    let mut open: Vec<String> = names.clone();
    loop {
        open.retain(|n| {
            let ep = &st.eps[n];
            ep.allowed < ep.target && budget >= cost(ep)
        });
        let Some(best) = open
            .iter()
            .max_by(|a, b| {
                let key = |n: &String| {
                    let ep = &st.eps[n];
                    ep.rate.max(1e-9) / f64::from(ep.allowed - ep.floor.min(ep.allowed) + 1)
                };
                key(a).total_cmp(&key(b))
            })
            .cloned()
        else {
            break;
        };
        let ep = st.eps.get_mut(&best).expect("listed");
        budget -= cost(ep);
        ep.allowed += 1;
    }
}

fn calibrate<S: Spawner>(
    st: &mut State<S>,
    set: &PoolSettings,
    now: Instant,
    default_mem: u64,
    launches: &mut Vec<(String, Arc<S::Image>, u64, bool)>,
) {
    let start_batch = |st: &mut State<S>, endpoint: &str, n: u32, launches: &mut Vec<_>| -> bool {
        let ep = st.eps.get_mut(endpoint).expect("exists");
        let Phase::Ready(image) = &ep.phase else {
            return false;
        };
        let need = u64::from(n) * ep.worker_memory(default_mem);
        if st.budget.saturating_sub(st.pooled) < need {
            return false;
        }
        for _ in 0..n {
            launches.push((endpoint.to_string(), image.clone(), ep.generation, true));
        }
        ep.starting += n;
        ep.spawned += u64::from(n);
        st.starting_total += n;
        true
    };
    match &mut st.calib {
        Calib::Pending { max } => {
            let max = *max;
            let Some((name, generation)) = st
                .eps
                .iter()
                .find(|(_, e)| matches!(e.phase, Phase::Ready(_)))
                .map(|(n, e)| (n.clone(), e.generation))
            else {
                return;
            };
            if st.starting_total > 0 {
                return; // let earlier spawns finish for a clean measurement
            }
            if st.eps.values().any(|e| matches!(e.phase, Phase::Building)) {
                return; // image builds would distort the measurement
            }
            if start_batch(st, &name, 2, launches) {
                st.calib = Calib::Running {
                    endpoint: name,
                    generation,
                    n: 2,
                    max,
                    outstanding: 2,
                    round: 1,
                    results: Vec::new(),
                    previous: None,
                };
            } else {
                finish_calibration(st, set, 2, "not enough memory to measure");
            }
        }
        Calib::Running {
            endpoint,
            generation,
            n,
            max,
            outstanding,
            round,
            results,
            previous,
        } => {
            let ep_ok = st
                .eps
                .get(endpoint.as_str())
                .is_some_and(|e| e.generation == *generation);
            if !ep_ok {
                let fallback = previous.map(|p| p.0).unwrap_or(2);
                finish_calibration(st, set, fallback, "the endpoint changed during calibration");
                return;
            }
            if *outstanding > 0 {
                return;
            }
            if results.len() < (*n * *round) as usize {
                let fallback = previous.map(|p| p.0).unwrap_or(2);
                finish_calibration(st, set, fallback, "a worker failed to start");
                return;
            }
            let (cur_n, max_n) = (*n, *max);
            if *round < CALIBRATION_ROUNDS {
                // The same batch size again, for a steadier median.
                *round += 1;
                *outstanding = cur_n;
                let name = endpoint.clone();
                let fallback = previous.map(|p| p.0).unwrap_or(2);
                if !start_batch(st, &name, cur_n, launches) {
                    finish_calibration(st, set, fallback, "not enough memory to measure");
                }
                return;
            }
            let m = median(results);
            tracing::debug!(
                "calibration: {cur_n} parallel startups, median {:.1} ms over {} samples",
                m * 1000.0,
                results.len()
            );
            if let Some((prev_n, _)) =
                previous.filter(|&(_, prev_m)| m >= prev_m * SLOWDOWN && m - prev_m >= JITTER_SECS)
            {
                finish_calibration(st, set, prev_n, "slowdown measured");
                return;
            }
            if cur_n + 2 > max_n {
                finish_calibration(st, set, cur_n, "reached the calibration maximum");
                return;
            }
            let name = endpoint.clone();
            *previous = Some((cur_n, m));
            *n = cur_n + 2;
            *outstanding = cur_n + 2;
            *round = 1;
            results.clear();
            if !start_batch(st, &name, cur_n + 2, launches) {
                finish_calibration(st, set, cur_n, "not enough memory for a larger batch");
            }
        }
        Calib::Done => {}
    }
    let _ = now;
}

fn finish_calibration<S: Spawner>(st: &mut State<S>, set: &PoolSettings, limit: u32, why: &str) {
    st.limit = limit.max(1);
    st.calibrated = Some(st.limit);
    st.calib = Calib::Done;
    tracing::info!("parallel startup limit calibrated to {} ({why})", st.limit);
    if let Some(f) = &set.calibration_file {
        let body = serde_json::to_vec(&SavedCalibration {
            parallel_limit: st.limit,
        })
        .expect("serialises");
        if let Err(e) = std::fs::write(f, body) {
            tracing::warn!("cannot save calibration to {}: {e}", f.display());
        }
    }
}

fn is_slow(secs: f64, baseline: f64) -> bool {
    secs > baseline * SLOWDOWN && secs - baseline >= JITTER_SECS
}

fn aimd<S: Spawner>(st: &mut State<S>, now: Instant) {
    if st.last_change.is_some_and(|t| now - t < AIMD_COOLDOWN) {
        return;
    }
    let recent: Vec<(f64, f64, u32)> = st
        .eps
        .values()
        .filter(|e| e.last_startup_at.is_some_and(|t| now - t <= RECENT))
        .filter_map(|e| Some((e.startup_ewma?, e.baseline?, e.slow_streak)))
        .collect();
    if recent.is_empty() {
        st.good_since = None;
        return;
    }
    if recent
        .iter()
        .any(|&(e, b, streak)| is_slow(e, b) && streak >= SUSTAINED_SLOW)
    {
        let cut = (st.limit * 3 / 4).min(st.limit.saturating_sub(1)).max(1);
        if cut != st.limit {
            tracing::info!(
                "startups slowed down; parallel startup limit {} -> {cut}",
                st.limit
            );
            st.limit = cut;
            st.limit_cuts += 1;
        }
        // Further cuts need fresh evidence.
        for e in st.eps.values_mut() {
            e.slow_streak = 0;
        }
        st.last_change = Some(now);
        st.good_since = None;
    } else if recent.iter().all(|&(e, b, _)| e <= b * NEAR_BASELINE) {
        let since = *st.good_since.get_or_insert(now);
        if now - since >= AIMD_GROWTH_AFTER && st.saturated_at.is_some_and(|t| now - t <= RECENT) {
            st.limit += 1;
            st.limit_raises += 1;
            tracing::info!(
                "startups at baseline; parallel startup limit raised to {}",
                st.limit
            );
            st.last_change = Some(now);
            st.good_since = Some(now);
        }
    } else {
        st.good_since = None;
    }
}

fn launch<S: Spawner>(
    shared: Arc<Shared<S>>,
    name: String,
    image: Arc<S::Image>,
    generation: u64,
    calibrating: bool,
    concurrent: u32,
) {
    tokio::spawn(async move {
        let t0 = Instant::now();
        let result = shared.spawner.spawn(&name, &image).await;
        let secs = t0.elapsed().as_secs_f64();
        let memory = result.as_ref().ok().and_then(Worker::memory_bytes);
        let now = Instant::now();
        let mut victims = Vec::new();
        {
            let mut st = shared.state.lock().expect("pool lock");
            st.starting_total = st.starting_total.saturating_sub(1);
            if calibrating {
                if let Calib::Running {
                    outstanding,
                    results,
                    generation: g,
                    ..
                } = &mut st.calib
                {
                    *outstanding = outstanding.saturating_sub(1);
                    if result.is_ok() && *g == generation {
                        results.push(secs);
                    }
                }
            }
            // Startups cut short by a shutdown are not failures.
            let stopping = st.shutdown;
            match st.eps.get_mut(&name) {
                Some(ep) => {
                    ep.starting = ep.starting.saturating_sub(1);
                    match result {
                        Ok(w) if ep.generation == generation => {
                            // Calibration batches are oversubscribed on
                            // purpose; they would distort the statistics.
                            if !calibrating {
                                ep.record_startup(secs, now);
                                let i = concurrent.clamp(1, STARTUP_CONCURRENCY_LABELS) - 1;
                                ep.startups[i as usize].observe(Duration::from_secs_f64(secs));
                            }
                            ep.failures = 0;
                            ep.retry_at = None;
                            if let Some(m) = memory {
                                ep.memory_ewma = Some(match ep.memory_ewma {
                                    Some(e) => e + EWMA_ALPHA * (m as f64 - e),
                                    None => m as f64,
                                });
                            }
                            ep.deliver(w, memory, now);
                        }
                        Ok(w) => victims.push(w),
                        Err(e) if stopping => {
                            tracing::debug!("endpoint {name}: startup cut short by shutdown: {e}");
                        }
                        Err(e) if ep.generation == generation => {
                            ep.failures += 1;
                            let backoff =
                                Duration::from_secs(1 << ep.failures.min(5)).min(MAX_BACKOFF);
                            ep.retry_at = Some(now + backoff);
                            tracing::warn!("endpoint {name}: worker failed to start: {e}");
                            ep.last_error = Some(e.0);
                        }
                        Err(_) => {}
                    }
                }
                None => victims.extend(result.ok()),
            }
        }
        drop_workers(victims);
        shared.wake.notify_one();
    });
}
