// SPDX-License-Identifier: GPL-3.0-or-later
//! Several mothers for one endpoint image.
//!
//! A mother forks one worker at a time, so the forks of one endpoint queue
//! up behind each other. Measured on a 32-CPU machine, one mother managed
//! about 410 forks a second, busy 99 % of the time; two mothers of the same
//! image managed about 700 a second, with each fork taking about as long as
//! before. So when the forks of an endpoint keep its mothers busy, it gets
//! another mother.
//!
//! - **Busy share.** A mother counts as busy from the moment it takes a fork
//!   request until it has answered. Every [`WINDOW`], the time the mothers
//!   were busy is divided by the time they had: their busy share.
//! - **Adding.** Over [`ADD_ABOVE`] (half the time), another mother starts.
//!   Well before saturation, because forks arrive in bursts, and a startup
//!   waits for the mother long before the mother is busy all the time. Only
//!   one starts at a time, and it takes forks only once it is ready, so that
//!   loading the image does not hold up a fork request.
//! - **Only if it helps.** Forks of several mothers overlap only while
//!   there are CPUs for them; on a busy machine each fork takes longer
//!   instead, and the mothers stay as busy as before. So the first full
//!   window after a mother joins is compared with the one before it: the
//!   mothers' capacity, their number divided by the mean fork time, must
//!   have grown by [`MIN_GAIN`]. Otherwise the new mother is retired again,
//!   and none is added for [`HOLD`]. (On a 4-CPU machine, 3 mothers forked
//!   about 370 workers a second and 4 no more: each fork took 8 ms, not 5.)
//! - **At most** as many mothers as worker startups may run at once (the
//!   calibrated parallel startup limit): more could never be busy together.
//! - **Retiring.** When the remaining mothers would have been busy less
//!   than [`RETIRE_BELOW`] of the time without one of them, for
//!   [`RETIRE_AFTER`], the newest mother is stopped. Its workers are not
//!   affected. There is always at least one mother.
//! - **Dispatch.** A fork goes to the mother with the fewest requests in
//!   hand (the oldest one when they tie).

use super::{ChildStdio, ForkError, ForkTiming, Mother, schedstat};
use mp_maxima::image::Manifest;
use mp_sandbox::ForkPlan;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How often the busy share is computed and acted upon.
pub const WINDOW: Duration = Duration::from_secs(5);
/// Busy share above which another mother starts.
pub const ADD_ABOVE: f64 = 0.5;
/// Busy share the remaining mothers would have without one, below which
/// that one is retired (once it has stayed there for [`RETIRE_AFTER`]).
pub const RETIRE_BELOW: f64 = 0.25;
/// How long the load must stay low before a mother is retired.
pub const RETIRE_AFTER: Duration = Duration::from_secs(180);
/// How much a new mother must add to the mothers' capacity to stay.
pub const MIN_GAIN: f64 = 1.1;
/// How long no mother is added after one did not help.
pub const HOLD: Duration = Duration::from_secs(120);
/// Forks in a window below which it says nothing about capacity.
const MIN_FORKS: u32 = 20;

/// The mothers of one endpoint image.
pub struct Mothers {
    endpoint: String,
    manifest: Manifest,
    isolation: Arc<dyn mp_sandbox::Isolation>,
    /// Where the mothers run and keep their compiled code (shared: the
    /// first compiles it, the others start once it exists).
    dir: PathBuf,
    /// The most mothers allowed: the calibrated parallel startup limit, as
    /// the pool last reported it (1 until calibrated).
    max: AtomicU32,
    inner: Mutex<Inner>,
}

struct Slot {
    mother: Arc<Mother>,
    in_hand: u32,
}

struct Inner {
    slots: Vec<Slot>,
    starting: bool,
    window_start: Instant,
    /// Busy time of all mothers in the current window.
    window_busy: Duration,
    /// Forks answered in the current window.
    window_forks: u32,
    /// The mothers' capacity (forks a second if all were busy) before the
    /// newest joined, while it is on trial.
    trial: Option<f64>,
    /// No mother is added before then.
    hold_until: Option<Instant>,
    /// The last window's busy share.
    share: f64,
    low_since: Option<Instant>,
    /// CPU time of retired mothers, so that the totals keep growing.
    retired_cpu: (Duration, Duration),
}

/// What to do with the mothers after a window.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Decision {
    Keep,
    Add,
    Retire,
}

/// The decision after a window with busy share `share` and `n` mothers,
/// `max` allowed; `can_add` unless one is on its way or adding is on hold.
/// `low_since` is when the load first fell low enough to retire one; it is
/// updated.
pub(crate) fn decide(
    share: f64,
    n: u32,
    can_add: bool,
    max: u32,
    low_since: &mut Option<Instant>,
    now: Instant,
) -> Decision {
    if share > ADD_ABOVE {
        *low_since = None;
        return if can_add && n < max.max(1) {
            Decision::Add
        } else {
            Decision::Keep
        };
    }
    // Too many for the limit (it was lowered), or the load is low enough
    // that one fewer would do.
    if n > max.max(1) {
        *low_since = None;
        return Decision::Retire;
    }
    if n > 1 && share * f64::from(n) / f64::from(n - 1) < RETIRE_BELOW {
        let since = *low_since.get_or_insert(now);
        if now - since >= RETIRE_AFTER {
            *low_since = None;
            return Decision::Retire;
        }
        return Decision::Keep;
    }
    *low_since = None;
    Decision::Keep
}

impl Mothers {
    /// One mother for `endpoint`'s image, started on first use; more
    /// follow while they are busy, up to `max`.
    pub fn new(
        endpoint: &str,
        manifest: &Manifest,
        dir: &Path,
        isolation: Arc<dyn mp_sandbox::Isolation>,
    ) -> Self {
        Mothers {
            endpoint: endpoint.to_string(),
            manifest: manifest.clone(),
            isolation: isolation.clone(),
            dir: dir.to_path_buf(),
            max: AtomicU32::new(1),
            inner: Mutex::new(Inner {
                slots: vec![Slot {
                    mother: Arc::new(Mother::new(endpoint, manifest, dir, &*isolation)),
                    in_hand: 0,
                }],
                starting: false,
                window_start: Instant::now(),
                window_busy: Duration::ZERO,
                window_forks: 0,
                trial: None,
                hold_until: None,
                share: 0.0,
                low_since: None,
                retired_cpu: (Duration::ZERO, Duration::ZERO),
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().expect("mothers lock")
    }

    /// [`Mother::fork_timed`] on the mother with the fewest requests in
    /// hand.
    pub async fn fork_timed(
        self: &Arc<Self>,
        plan: ForkPlan,
        stdio: ChildStdio,
        exec: Option<&[String]>,
    ) -> (Result<u32, ForkError>, ForkTiming) {
        let mother = {
            let mut inner = self.lock();
            let slot = inner
                .slots
                .iter_mut()
                .min_by_key(|s| s.in_hand)
                .expect("always one mother");
            slot.in_hand += 1;
            slot.mother.clone()
        };
        let asked = Instant::now();
        let (result, timing) = mother.fork_timed(plan, stdio, exec).await;
        let busy = asked.elapsed().saturating_sub(timing.queued);
        let mut inner = self.lock();
        if let Some(slot) = inner
            .slots
            .iter_mut()
            .find(|s| Arc::ptr_eq(&s.mother, &mother))
        {
            slot.in_hand -= 1;
        }
        inner.window_busy += busy;
        inner.window_forks += 1;
        self.tend_locked(&mut inner);
        (result, timing)
    }

    /// Computes the busy share once a window is over and adds or retires a
    /// mother if called for, allowing at most `max` mothers. Called
    /// regularly by the pool, so that extra mothers are retired also when
    /// forks stop altogether.
    pub fn tend(self: &Arc<Self>, max: u32) {
        self.max.store(max, Ordering::Relaxed);
        let mut inner = self.lock();
        self.tend_locked(&mut inner);
    }

    fn tend_locked(self: &Arc<Self>, inner: &mut Inner) {
        let now = Instant::now();
        let elapsed = now - inner.window_start;
        if elapsed < WINDOW {
            return;
        }
        let n = inner.slots.len() as u32;
        let busy = inner.window_busy.as_secs_f64();
        // A fork counts in the window it ends in, all of it, so a saturated
        // window can come out a little over 1.
        inner.share = (busy / (elapsed.as_secs_f64() * f64::from(n))).min(1.0);
        // Forks a second the mothers could answer if all were busy.
        let capacity = (inner.window_forks >= MIN_FORKS && busy > 0.0)
            .then(|| f64::from(n) * f64::from(inner.window_forks) / busy);
        inner.window_start = now;
        inner.window_busy = Duration::ZERO;
        inner.window_forks = 0;
        if let Some(before) = inner.trial.take() {
            if let Some(after) = capacity.filter(|&c| c < before * MIN_GAIN) {
                let slot = inner.slots.pop().expect("the one on trial");
                Self::retire(inner, slot);
                inner.hold_until = Some(now + HOLD);
                tracing::info!(
                    "endpoint {}: fork spawner: another mother did not help (capacity {before:.0} -> {after:.0} forks/s; the CPUs are likely busy); retired it, {} left, none added for {HOLD:?}",
                    self.endpoint,
                    inner.slots.len()
                );
                return;
            }
        }
        let can_add = !inner.starting && inner.hold_until.is_none_or(|t| now >= t);
        let max = self.max.load(Ordering::Relaxed);
        match decide(inner.share, n, can_add, max, &mut inner.low_since, now) {
            Decision::Keep => {}
            Decision::Add => {
                inner.starting = true;
                inner.trial = capacity;
                let me = self.clone();
                let share = inner.share;
                tokio::spawn(async move { me.add(share).await });
            }
            Decision::Retire => {
                // The newest.
                let slot = inner.slots.pop().expect("more than one");
                Self::retire(inner, slot);
                tracing::info!(
                    "endpoint {}: fork spawner: mothers busy {:.0} % of the time; retired one, {} left",
                    self.endpoint,
                    inner.share * 100.0,
                    inner.slots.len()
                );
            }
        }
    }

    /// Keeps a retired mother's CPU time. The mother stops once the forks
    /// it is answering are done (they hold it); its workers live on.
    fn retire(inner: &mut Inner, slot: Slot) {
        if let Some((run, wait)) = slot.mother.pid().and_then(schedstat) {
            inner.retired_cpu.0 += run;
            inner.retired_cpu.1 += wait;
        }
    }

    async fn add(self: Arc<Self>, share: f64) {
        let mother = Arc::new(Mother::new(
            &self.endpoint,
            &self.manifest,
            &self.dir,
            &*self.isolation,
        ));
        let started = mother.start_now().await;
        let mut inner = self.lock();
        inner.starting = false;
        match started {
            Ok(()) => {
                inner.slots.push(Slot { mother, in_hand: 0 });
                // A fresh window, all of it with the new mother, for the
                // trial.
                inner.window_start = Instant::now();
                inner.window_busy = Duration::ZERO;
                inner.window_forks = 0;
                tracing::info!(
                    "endpoint {}: fork spawner: mothers busy {:.0} % of the time; added one, now {}",
                    self.endpoint,
                    share * 100.0,
                    inner.slots.len()
                );
            }
            Err(e) => {
                inner.trial = None;
                tracing::warn!(
                    "endpoint {}: fork spawner: cannot start another mother: {e}",
                    self.endpoint
                );
            }
        }
    }

    /// How many mothers take forks now.
    pub fn count(&self) -> u32 {
        self.lock().slots.len() as u32
    }

    /// The last window's busy share (0 to 1).
    pub fn busy_share(&self) -> f64 {
        self.lock().share
    }

    /// The mothers' memory (PSS) together.
    pub fn memory_bytes(&self) -> u64 {
        self.lock()
            .slots
            .iter()
            .map(|s| s.mother.memory_bytes())
            .sum()
    }

    /// The mothers' CPU time since the first started, retired ones
    /// included: on a CPU, and waiting for one.
    pub fn cpu(&self) -> Option<(Duration, Duration)> {
        let inner = self.lock();
        let mut total = inner.retired_cpu;
        let mut any = total != (Duration::ZERO, Duration::ZERO);
        for s in &inner.slots {
            if let Some((run, wait)) = s.mother.pid().and_then(schedstat) {
                total.0 += run;
                total.1 += wait;
                any = true;
            }
        }
        any.then_some(total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adds_a_mother_when_busy_within_the_limit() {
        let now = Instant::now();
        let mut low = None;
        assert_eq!(decide(0.6, 1, true, 4, &mut low, now), Decision::Add);
        assert_eq!(decide(0.6, 1, false, 4, &mut low, now), Decision::Keep);
        assert_eq!(decide(0.9, 4, true, 4, &mut low, now), Decision::Keep);
        assert_eq!(decide(0.4, 1, true, 4, &mut low, now), Decision::Keep);
        // Without a calibrated limit yet (0), one mother.
        assert_eq!(decide(0.9, 1, true, 0, &mut low, now), Decision::Keep);
    }

    #[test]
    fn retires_only_after_the_load_stayed_low() {
        let t0 = Instant::now();
        let mut low = None;
        // Two mothers at 10 %: one alone would be at 20 %, below 25 %.
        assert_eq!(decide(0.1, 2, true, 4, &mut low, t0), Decision::Keep);
        assert_eq!(low, Some(t0));
        assert_eq!(
            decide(0.1, 2, true, 4, &mut low, t0 + RETIRE_AFTER / 2),
            Decision::Keep
        );
        // A busy window in between starts the wait again.
        assert_eq!(
            decide(0.2, 2, true, 4, &mut low, t0 + RETIRE_AFTER / 2),
            Decision::Keep
        );
        assert_eq!(low, None);
        let t1 = t0 + RETIRE_AFTER;
        assert_eq!(decide(0.1, 2, true, 4, &mut low, t1), Decision::Keep);
        assert_eq!(
            decide(0.1, 2, true, 4, &mut low, t1 + RETIRE_AFTER),
            Decision::Retire
        );
        // Never the last one.
        let mut low = None;
        assert_eq!(decide(0.0, 1, true, 4, &mut low, t1), Decision::Keep);
        assert_eq!(
            decide(0.0, 1, true, 4, &mut low, t1 + RETIRE_AFTER * 2),
            Decision::Keep
        );
    }

    #[test]
    fn retires_at_once_above_a_lowered_limit() {
        let mut low = None;
        assert_eq!(
            decide(0.3, 3, true, 2, &mut low, Instant::now()),
            Decision::Retire
        );
    }
}
